mod audio;
mod custom_event;
mod java;
mod keycodes;
mod navigator;
mod sha256;
mod trace;

use custom_event::RuffleEvent;

use jni::{
    errors::ThrowRuntimeExAndDefault,
    jni_sig, jni_str,
    objects::{JObject, JString},
    sys::{self, jint, jobject},
    Env, EnvUnowned, JavaVM,
};
use keycodes::{android_key_event_to_ruffle_key_descriptor, key_tag_to_key_descriptor};
use std::any::Any;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{mpsc, MutexGuard};
use std::time::Duration;
use std::{
    panic,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
use wgpu::rwh::{AndroidDisplayHandle, HasWindowHandle, RawDisplayHandle};

use android_activity::input::{InputEvent, KeyAction, MotionAction};
use android_activity::{AndroidApp, AndroidAppWaker, InputStatus, MainEvent, PollEvent};
use backtrace::Backtrace;
use jni::objects::JClass;

use audio::AAudioAudioBackend;
use url::Url;

use ruffle_common::duration::FloatDuration;
use ruffle_core::{
    backend::navigator::OwnedFuture,
    events::{LogicalKey, MouseButton, PlayerEvent},
    tag_utils::SwfMovieData,
    Player, PlayerBuilder, PlayerMode, ViewportDimensions,
};
use ruffle_frontend_utils::backends::storage::DiskStorageBackend;
use ruffle_frontend_utils::content::PlayingContent;
use ruffle_frontend_utils::{backends::navigator::FutureSpawner, content::ContentDescriptor};

use crate::navigator::{AndroidNavigatorInterface, CachingNavigatorBackend};
use crate::trace::FileLogBackend;
use java::JavaInterface;
use ruffle_render_wgpu::{backend::WgpuRenderBackend, target::SwapChainTarget};

/// A unique identifier for a given `Player` instance.
/// Used to track which player any currently executing future is bound to.
#[derive(Copy, Clone, Eq, PartialEq)]
struct PlayerId(i64);

impl PlayerId {
    fn new() -> Self {
        use std::sync::atomic::{AtomicI64, Ordering};

        static NEXT: AtomicI64 = AtomicI64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(id >= 0, "PlayerId overflowed!");
        Self(id)
    }
}

/// A `Player`-bound future that is currently running.
pub struct PlayerRunnable(async_task::Runnable<PlayerId>);

/// Represents a current Player and any associated state with that player,
/// which may be lost when this Player is closed (dropped)
struct ActivePlayer {
    id: PlayerId,
    player: Arc<Mutex<Player>>,
}

#[derive(Clone)]
pub struct EventSender {
    sender: Sender<RuffleEvent>,
    waker: AndroidAppWaker,
}

impl EventSender {
    pub fn send(&self, event: RuffleEvent) {
        if self.sender.send(event).is_ok() {
            self.waker.wake();
        }
    }
}

/// A bare-bones executor that schedules tasks on the winit event loop.
struct AndroidExecutor {
    event_loop: EventSender,
    player_id: PlayerId,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for AndroidExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        // Discard any errors.
        let future = async {
            if let Err(e) = future.await {
                tracing::error!("Async error: {}", e);
            }
        };

        let event_loop = self.event_loop.clone();
        let scheduler = move |task| {
            let event = RuffleEvent::TaskPoll(PlayerRunnable(task));
            event_loop.send(event)
        };

        let (runnable, task) = async_task::Builder::new()
            .metadata(self.player_id)
            .spawn_local(|_| future, scheduler);

        // The future should run in the background.
        task.detach();
        // Immediately schedule the future to be polled for the first time.
        runnable.schedule();
    }
}

#[tokio::main]
async fn run(app: AndroidApp) {
    let mut last_frame_time = Instant::now();
    let mut next_frame_time = Some(Instant::now());
    // v14 diagnostics: tick heartbeat (see tick site below).
    let mut tick_count: u64 = 0;
    let mut tick_heartbeat_at = Instant::now();
    let mut tick_heartbeat_count: u64 = 0;
    let mut tasks_drained_total: u64 = 0;
    let mut tasks_heartbeat_count: u64 = 0;
    let mut quit = false;
    let (sender, receiver) = mpsc::channel::<RuffleEvent>();
    let mut native_window: Option<ndk::native_window::NativeWindow> = None;
    let mut playerbox: Option<ActivePlayer> = None;
    let sender = EventSender {
        sender,
        waker: app.create_waker(),
    };

    log::info!("Starting event loop...");
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut sys::JavaVM) };
    // This is a global reference, so it can only be borrowed, not wrapped as a local one.
    let activity_raw = app.activity_as_ptr() as jobject;

    let (trace_output, android_storage_dir) = vm
        .attach_current_thread(|env| -> jni::errors::Result<_> {
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
            let trace_output = JavaInterface::get_trace_output(env, &activity);
            let android_storage_dir = JavaInterface::get_android_data_storage_dir(env, &activity);
            let _ = unsafe {
                env.set_rust_field(&*activity, jni_str!("eventLoopHandle"), sender.clone())
            };
            // Lets reqwest verify server certificates using Android's trust store.
            let context = env.new_local_ref(&*activity)?;
            rustls_platform_verifier::android::init_with_env(env, context)?;
            Ok((trace_output, android_storage_dir))
        })
        .expect("JNI calls on the main thread must succeed");

    while !quit {
        let loop_start = Instant::now();
        let mut needs_redraw = false;
        // v16: compute the poll timeout from *now*, not from
        // last_frame_time. The old formula could yield a zero timeout
        // whenever time_til_next_frame() was 0, spinning the loop at
        // ~50k ticks/sec with dt≈0 (v15 trace: ticks_delta≈270k/5s,
        // needs_render=false) and starving frame advancement, so
        // Loader complete events (fired from run_exit_frame) never
        // arrived and the game busy-waited forever at battle load.
        // Clamp to [1ms, 100ms] so we always sleep a little and dt
        // stays real.
        app.poll_events(
            Some(
                next_frame_time
                    .and_then(|next| next.checked_duration_since(Instant::now()))
                    .unwrap_or_else(|| Duration::from_millis(100))
                    .clamp(Duration::from_millis(1), Duration::from_millis(100)),
            ),
            |event| {
                match event {
                    PollEvent::Main(event) => match event {
                        MainEvent::Destroy => {
                            if let Some(player) = playerbox.as_ref() {
                                let mut player_lock = player.player.lock().unwrap();
                                player_lock.flush_shared_objects();
                            }
                            quit = true;
                        }
                        MainEvent::WindowResized { .. } => {
                            if let Some(player) = playerbox.as_ref() {
                                let mut player_lock = player.player.lock().unwrap();
                                let window = native_window
                                    .as_ref()
                                    .expect("native_window should be Some for a WindowResized");
                                log::info!(
                                    "WindowResized: {} x {}",
                                    window.width(),
                                    window.height()
                                );
                                let viewport_scale_factor = app
                                    .config()
                                    .density()
                                    .map(|dpi| dpi as f64 / 160.0)
                                    .unwrap_or(1.0);
                                let dimensions = ViewportDimensions {
                                    width: window.width() as u32,
                                    height: window.height() as u32,
                                    scale_factor: viewport_scale_factor,
                                };
                                player_lock.set_viewport_dimensions(dimensions);
                                needs_redraw = true;
                            }
                        }
                        MainEvent::Resume { .. } => {
                            if let Some(player) = playerbox.as_ref() {
                                if let Some(window) = native_window.as_ref() {
                                    // [NA] For some reason we can get negative sizes during a resume...
                                    if window.width() > 0 && window.height() > 0 {
                                        unsafe {
                                            let mut player = player
                                                .player
                                                .lock()
                                                .unwrap();

                                            let renderer = <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(
                                                player.renderer_mut(),
                                            )
                                            .unwrap();

                                            renderer.recreate_surface_unsafe(
                                                wgpu::SurfaceTargetUnsafe::RawHandle {
                                                    raw_display_handle:
                                                        Some(RawDisplayHandle::Android(
                                                            AndroidDisplayHandle::new(),
                                                        )),
                                                    raw_window_handle: window
                                                        .window_handle()
                                                        .unwrap()
                                                        .into(),
                                                },
                                                (window.width() as u32, window.height() as u32),
                                            )
                                            .unwrap();
                                        }
                                    }
                                }
                            }
                        }
                        MainEvent::InitWindow { .. } => {
                            native_window = app.native_window();
                            let window = native_window
                                .as_ref()
                                .expect("native_window should be Some after InitWindow");
                            let viewport_scale_factor = app
                                .config()
                                .density()
                                .map(|dpi| dpi as f64 / 160.0)
                                .unwrap_or(1.0);
                            let dimensions = ViewportDimensions {
                                width: window.width() as u32,
                                height: window.height() as u32,
                                scale_factor: viewport_scale_factor,
                            };
                            log::info!(
                                "Init window: {} x {} (is existing: {})",
                                window.width(),
                                window.height(),
                                playerbox.is_some()
                            );

                            if let Some(activeplayer) = &playerbox {
                                let mut player_lock = activeplayer.player.lock().unwrap();
                                unsafe {
                                    let renderer = <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(
                                        player_lock.renderer_mut(),
                                    )
                                    .unwrap();

                                    renderer.recreate_surface_unsafe(
                                        wgpu::SurfaceTargetUnsafe::RawHandle {
                                            raw_display_handle: Some(RawDisplayHandle::Android(
                                                AndroidDisplayHandle::new(),
                                            )),
                                            raw_window_handle: window
                                                .window_handle()
                                                .unwrap()
                                                .into(),
                                        },
                                        (window.width() as u32, window.height() as u32),
                                    )
                                    .unwrap();
                                }
                                player_lock.set_is_playing(true);
                            } else {
                                let renderer = unsafe {
                                    // TODO: make this take an Arc<Window> instead?
                                    WgpuRenderBackend::for_window_unsafe(
                                        wgpu::SurfaceTargetUnsafe::RawHandle {
                                            raw_display_handle: Some(RawDisplayHandle::Android(
                                                AndroidDisplayHandle::new(),
                                            )),
                                            raw_window_handle: window
                                                .window_handle()
                                                .unwrap()
                                                .into(),
                                        },
                                        (dimensions.width, dimensions.height),
                                        wgpu::Backends::GL,
                                        wgpu::PowerPreference::HighPerformance,
                                        None,
                                    )
                                    .unwrap()
                                };
                                // Jinglingpai fix: fetch the real SWF URI *before*
                                // building the player, so the navigator's base URL
                                // is the movie's real URL. Relative fetches from
                                // the movie (e.g. config/blitz.xml) are resolved
                                // against this base; the previous hardcoded
                                // `file://movie.swf` made them resolve to local
                                // file paths that do not exist.
                                //
                                // Route A: the root movie is the bundled
                                // host.swf (local bytes via get_swf_bytes),
                                // and this URI is its web identity — the
                                // game's play page with sign/sid in the
                                // query. The host loads the real game from
                                // there, so relative resources resolve
                                // against jl.61.com as on the web.
                                let (url, bytes) = with_activity(&app, |env, activity| {
                                    (
                                        JavaInterface::get_swf_uri(env, activity),
                                        JavaInterface::get_swf_bytes(env, activity),
                                    )
                                })
                                .unwrap();
                                let movie_url = Url::parse(&url)
                                    .unwrap_or_else(|_| Url::parse("file://movie.swf").unwrap());
                                // Jinglingpai: capture the URL's query parameters
                                // (sign/sid) now, before movie_url is moved into
                                // the navigator below; they are forwarded as
                                // flashvars when the root movie is fetched, and
                                // SwfMovieData also extracts them from the URL
                                // for the local-bytes path.
                                let root_movie_parameters: Vec<(String, String)> =
                                    movie_url
                                        .query_pairs()
                                        .map(|(key, value)| {
                                            (key.into_owned(), value.into_owned())
                                        })
                                        .collect();
                                log::info!(
                                    "Root movie identity: {} ({} local bytes, parameters: {:?})",
                                    url,
                                    bytes.as_ref().map_or(0, |b| b.len()),
                                    root_movie_parameters
                                        .iter()
                                        .map(|(key, _)| key.as_str())
                                        .collect::<Vec<_>>()
                                );
                                // Web identity: send the play page as Referer
                                // on resource fetches, like a browser would.
                                let referer = if movie_url.scheme() == "http"
                                    || movie_url.scheme() == "https"
                                {
                                    let mut referer = movie_url.clone();
                                    referer.set_query(None);
                                    Some(referer)
                                } else {
                                    None
                                };
                                let player_id = PlayerId::new();

                                let future_spawner = AndroidExecutor {
                                    event_loop: sender.clone(),
                                    player_id,
                                };

                                // Jinglingpai v6: our own navigator backend
                                // with a persistent HTTP cache, timeouts,
                                // retries and fetch logging (the upstream
                                // backend had none of these; one stalled
                                // file on the game's slow resource chain
                                // hung loading forever, and every restart
                                // re-downloaded everything). It also never
                                // upgrades http to https: jl.61.com is an
                                // http-only game host, and the upstream
                                // upgrade rewrote every fetch to
                                // https://jl.61.com/... where it failed
                                // silently (v1 white / v2 black screen).
                                // Cache and fetch log live next to
                                // trace.log in the app-specific external
                                // files dir (no root needed to inspect).
                                let shell_dir = trace_output
                                    .as_deref()
                                    .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                                    .unwrap_or_else(|| android_storage_dir.clone());
                                let navigator = CachingNavigatorBackend::new(
                                    movie_url.clone(),
                                    referer,
                                    future_spawner,
                                    ruffle_core::backend::navigator::SocketMode::Allow,
                                    Rc::new(PlayingContent::DirectFile(ContentDescriptor::new_remote(movie_url))),
                                    AndroidNavigatorInterface,
                                    shell_dir.join("http-cache"),
                                    shell_dir.join("fetch.log"),
                                    shell_dir.join("used-resources.txt"),
                                );

                                playerbox = Some(ActivePlayer {
                                    id: player_id,
                                    player: PlayerBuilder::new()
                                            // v14: Debug mode so uncaught AVM2
                                            // errors are traced to trace.log
                                            // (Release mode swallows them).
                                            .with_player_mode(PlayerMode::Debug)
                                            .with_renderer(renderer)
                                            .with_audio(AAudioAudioBackend::new().unwrap())
                                            .with_storage(Box::new(DiskStorageBackend::new(android_storage_dir.clone())))
                                            .with_navigator(navigator)
                                            .with_log(FileLogBackend::new(trace_output.as_deref()))
                                            .with_video(
                                                ruffle_video_software::backend::SoftwareVideoBackend::new(),
                                            )
                                        .build(),
                                    }
                                );

                                let player = &playerbox.as_ref().unwrap().player;
                                let mut player_lock = player.lock().unwrap();

                                // Jinglingpai v11: register the Android
                                // system CJK font as device font. The
                                // bundled default_font (Noto Sans subset)
                                // has no Chinese glyphs, so dynamic text
                                // (story dialogue) rendered blank on
                                // device. Map the family names Chinese
                                // Flash games commonly request onto the
                                // system CJK face; data is Arc-shared.
                                {
                                    use ruffle_core::backend::ui::FontDefinition;
                                    use ruffle_core::font::{DefaultFont, FontFileData};
                                    use std::sync::Arc;
                                    let candidates = [
                                        "/system/fonts/NotoSansCJK-Regular.ttc",
                                        "/system/fonts/NotoSansCJK.ttc",
                                        "/system/fonts/DroidSansFallback.ttf",
                                        "/system/fonts/NotoSansSC-Regular.otf",
                                    ];
                                    let mut registered = false;
                                    for path in candidates {
                                        if let Ok(data) = std::fs::read(path) {
                                            let shared: Arc<dyn AsRef<[u8]>> =
                                                Arc::new(data);
                                            // TTC face order for NotoSansCJK:
                                            // JP, KR, SC, TC, HK -> SC = 2.
                                            let index = if path.ends_with(".ttc") {
                                                2
                                            } else {
                                                0
                                            };
                                            // v14: also register bold/italic
                                            // variants (same face; v13 trace
                                            // showed bold lookups missing) and
                                            // the extra family names the game
                                            // requested.
                                            for name in [
                                                "Noto Sans CJK SC",
                                                "Microsoft YaHei",
                                                "SimSun",
                                                "SimHei",
                                                "NSimSun",
                                                "FangSong",
                                                "KaiTi",
                                                "Arial",
                                                "Arial Black",
                                                "Arial Bold",
                                                "Helvetica",
                                                "Times New Roman",
                                                "宋体",
                                                "_sans",
                                                "_serif",
                                                "_typewriter",
                                            ] {
                                                for (is_bold, is_italic) in [
                                                    (false, false),
                                                    (true, false),
                                                    (false, true),
                                                    (true, true),
                                                ] {
                                                    player_lock.register_device_font(
                                                        FontDefinition::FontFile {
                                                            name: name.into(),
                                                            is_bold,
                                                            is_italic,
                                                            data: FontFileData::new_shared(
                                                                shared.clone(),
                                                            ),
                                                            index,
                                                        },
                                                    );
                                                }
                                            }
                                            let names = vec![
                                                "Noto Sans CJK SC".to_string(),
                                                "Noto Sans".to_string(),
                                            ];
                                            player_lock.set_default_font(
                                                DefaultFont::Sans,
                                                names.clone(),
                                            );
                                            player_lock.set_default_font(
                                                DefaultFont::Serif,
                                                names.clone(),
                                            );
                                            player_lock.set_default_font(
                                                DefaultFont::Typewriter,
                                                names,
                                            );
                                            log::info!(
                                                "Registered system CJK device font from {path} index {index}"
                                            );
                                            registered = true;
                                            break;
                                        }
                                    }
                                    if !registered {
                                        log::warn!(
                                            "No system CJK font found; Chinese dynamic text may be blank"
                                        );
                                    }
                                }

                                if let Some(bytes) = bytes {
                                    // Local root movie bytes (route A: the
                                    // bundled host.swf). Its identity URL
                                    // carries sign/sid in the query, which
                                    // SwfMovieData extracts into the
                                    // movie's parameters (flashvars).
                                    let movie = SwfMovieData::from_data(&bytes, url, None, None).unwrap();
                                    player_lock.mutate_with_update_context(|context| {
                                        context.set_root_movie(movie);
                                    });
                                } else {
                                    // Jinglingpai fix: forward the movie URL's
                                    // query parameters (sign/sid, parsed from
                                    // the play page by the shell) as flashvars.
                                    // The completion callback in this ruffle
                                    // version is success-only (it receives the
                                    // loaded movie's header and never fires on
                                    // failure), so log its firing: the presence
                                    // of this line in trace.log proves the root
                                    // movie arrived, its absence is the failure
                                    // signal the old empty callback hid.
                                    player_lock.fetch_root_movie(
                                        url,
                                        root_movie_parameters,
                                        Box::new(|_header| {
                                            log::info!("Root movie fetch completed");
                                        }),
                                    )
                                }
                                player_lock.set_is_playing(true); // Desktop player will auto-play.

                                player_lock.set_letterbox(ruffle_core::config::Letterbox::On);

                                player_lock.set_viewport_dimensions(dimensions);

                                last_frame_time = Instant::now();
                                next_frame_time = Some(Instant::now());

                                log::info!("MOVIE STARTED");
                            }
                        }
                        MainEvent::TerminateWindow { .. }  => {
                            let player = &playerbox.as_ref().unwrap().player;
                            let mut player_lock = player.lock().unwrap();
                            player_lock.set_is_playing(false);
                        }
                        MainEvent::InputAvailable => {
                            if let Ok(mut inputs) = app.input_events_iter() {
                                while inputs.next(|input| match input {
                                    InputEvent::MotionEvent(event) => {
                                        let window = native_window.as_ref().unwrap();
                                        let pointer = event.pointer_index();
                                        let pointer = event.pointer_at_index(pointer);
                                        let coords: (i32, i32) = get_loc_in_window(&app);
                                        let mut x = pointer.x() as f64 - coords.0 as f64;
                                        let mut y = pointer.y() as f64 - coords.1 as f64;
                                        let view_size = get_view_size(&app).unwrap();
                                        x = x * window.width() as f64 / view_size.0 as f64;
                                        y = y * window.height() as f64 / view_size.1 as f64;
                                        let ruffle_event = match event.action() {
                                            MotionAction::Down | MotionAction::PointerDown | MotionAction::ButtonPress => {
                                                PlayerEvent::MouseDown {
                                                    x,
                                                    y,
                                                    button: MouseButton::Left, // TODO
                                                    index: None, // TODO
                                                }
                                            }
                                            MotionAction::Up | MotionAction::PointerUp | MotionAction::ButtonRelease => {
                                                PlayerEvent::MouseUp {
                                                    x,
                                                    y,
                                                    button: MouseButton::Left, // TODO
                                                }
                                            }
                                            MotionAction::Move => PlayerEvent::MouseMove { x, y },
                                            _ => return InputStatus::Unhandled,
                                        };

                                        if let Some(player) = playerbox.as_ref() {
                                            player
                                                .player
                                                .lock()
                                                .unwrap()
                                                .handle_event(ruffle_event);
                                        }

                                        InputStatus::Handled
                                    }
                                    InputEvent::KeyEvent(event) => {
                                        if let Some(player) = playerbox.as_ref() {
                                            let Some(key_descriptor) =
                                                android_key_event_to_ruffle_key_descriptor(event)
                                            else {
                                                return InputStatus::Unhandled;
                                            };
                                            let down;
                                            let ruffle_event = match event.action() {
                                                KeyAction::Down => {
                                                    down = true;
                                                    PlayerEvent::KeyDown {
                                                        key: key_descriptor,
                                                    }
                                                }
                                                KeyAction::Up => {
                                                    down = false;
                                                    PlayerEvent::KeyUp { key: key_descriptor }
                                                }
                                                _ => return InputStatus::Unhandled,
                                            };
                                            player
                                                .player
                                                .lock()
                                                .unwrap()
                                                .handle_event(ruffle_event);

                                            // TODO: Use `KeyEvent.unicode_char` when it's available:
                                            // https://github.com/rust-mobile/android-activity/issues/183
                                            if down {
                                                if let LogicalKey::Character(c) = key_descriptor.logical_key {
                                                    let event = PlayerEvent::TextInput { codepoint: c };
                                                    player.player.lock().unwrap().handle_event(event);
                                                }
                                            };

                                            needs_redraw = true;
                                        }

                                        InputStatus::Handled
                                    }
                                    _ => InputStatus::Unhandled,
                                }) {}
                            }
                        }
                        _ => {} // Something else happened but it's probably not important for now.
                    },
                    PollEvent::Wake => {} // A task tried to wake us, we'll recv it below
                    PollEvent::Timeout => {} // No events happened, we'll tick as normal below
                    _ => {}               // Unknown future event
                }
            },
        );

        // v18: drain ALL pending events per iteration. The old code
        // handled exactly one receiver event per loop, so async task
        // throughput equalled loop rate: at the ~50kHz busy-spin the
        // queue drained fine, but v17's 120Hz throttle capped task
        // completion at 120/sec and module loading starved (device:
        // main-city module load stuck 0% 1/1). Draining the queue
        // each iteration keeps task throughput unbounded while the
        // throttle keeps tick dt real. Cap the drain so a task that
        // endlessly re-queues itself cannot lock the loop forever.
        let mut drained = 0u32;
        // v19: count drained async tasks for heartbeat diagnostics.
        loop {
            drained += 1;
            if drained > 4096 {
                break;
            }
            match receiver.try_recv() {
            Err(_) => break,
            Ok(RuffleEvent::TaskPoll(task)) => {
                // Only run the task if it matches our current player;
                // otherwise it is stale, and should be cancelled (which
                // happens implicitly on drop).
                if let Some(player) = playerbox.as_ref() {
                    if *task.0.metadata() == player.id {
                        tasks_drained_total += 1;
                        task.0.run();
                    }
                }
            }
            Ok(RuffleEvent::VirtualKeyEvent {
                down,
                key_descriptor,
            }) => {
                if let Some(player) = playerbox.as_ref() {
                    let event = if down {
                        PlayerEvent::KeyDown {
                            key: key_descriptor,
                        }
                    } else {
                        PlayerEvent::KeyUp {
                            key: key_descriptor,
                        }
                    };
                    player.player.lock().unwrap().handle_event(event);

                    if down {
                        // TODO: Add shift/capslock and pass in uppercase characters accordingly
                        if let LogicalKey::Character(c) = key_descriptor.logical_key {
                            let event = PlayerEvent::TextInput { codepoint: c };
                            player.player.lock().unwrap().handle_event(event);
                        }
                    }
                }
            }
            Ok(RuffleEvent::RunContextMenuCallback(index)) => {
                if let Some(player) = playerbox.as_ref() {
                    player
                        .player
                        .lock()
                        .unwrap()
                        .run_context_menu_callback(index);
                }
            }
            Ok(RuffleEvent::ClearContextMenu) => {
                if let Some(player) = playerbox.as_ref() {
                    player.player.lock().unwrap().clear_custom_menu_items();
                }
            }
            Ok(RuffleEvent::RequestContextMenu) => {
                if let Some(player) = playerbox.as_ref() {
                    log::warn!("preparing context menu!");
                    let items = player.player.lock().unwrap().prepare_context_menu();
                    with_activity(&app, |env, activity| {
                        JavaInterface::show_context_menu(env, activity, &items)
                    })
                    .unwrap();
                }
            }
            }
        }

        let new_time = Instant::now();
        let dt = new_time.duration_since(last_frame_time).as_micros();
        if dt > 0 {
            last_frame_time = new_time;
            if let Some(player) = playerbox.as_ref() {
                if let Ok(mut player) = player.player.lock() {
                    player.tick(FloatDuration::from_millis(dt as f64 / 1000.0));
                    tick_count += 1;
                    // v14: 5s tick heartbeat to trace.log (warn tees
                    // there). Distinguishes an AVM freeze (ticks stop
                    // or dt explodes) from the game idly waiting on
                    // an event that never arrives (ticks normal).
                    if new_time.duration_since(tick_heartbeat_at).as_secs() >= 5 {
                        log::warn!(
                            "TICK heartbeat ticks_delta={} ticks_total={} last_dt_ms={:.1} needs_render={} tasks_delta={} is_playing={}",
                            tick_count - tick_heartbeat_count,
                            tick_count,
                            dt as f64 / 1000.0,
                            player.needs_render(),
                            tasks_drained_total - tasks_heartbeat_count,
                            player.is_playing()
                        );
                        tasks_heartbeat_count = tasks_drained_total;
                        tick_heartbeat_at = new_time;
                        tick_heartbeat_count = tick_count;
                    }
                    next_frame_time = Some(new_time + player.time_til_next_frame());
                    needs_redraw = player.needs_render();
                    let audio =
                        <dyn Any>::downcast_mut::<AAudioAudioBackend>(player.audio_mut()).unwrap();
                    audio.recreate_stream_if_needed();
                }
            } else {
                next_frame_time = None;
            }
        }

        if needs_redraw {
            if let Some(player) = playerbox.as_ref() {
                if let Ok(mut player) = player.player.lock() {
                    player.render();
                }
            }
        }

        // v17: hard-throttle the event loop to ~120Hz. v16's poll
        // timeout clamp was not enough: async task wakeups make
        // poll_events return immediately, so the loop still spun at
        // ~50k ticks/sec with dt sliced to microseconds (v16 trace:
        // ticks_delta 205k-443k/5s after pet/fight/570.swf loaded,
        // needs_render=false), starving timers/frame callbacks the
        // battle queue waits on. Sleep out the remainder of an 8ms
        // period so dt stays real and tick rate stays sane.
        let elapsed = loop_start.elapsed();
        let min_period = Duration::from_millis(8);
        if elapsed < min_period {
            std::thread::sleep(min_period - elapsed);
        }
    }

    let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
        // Ensure that we take the EventSender back, or we'll leak it
        let _: jni::errors::Result<EventSender> =
            unsafe { env.take_rust_field(&*activity, jni_str!("eventLoopHandle")) };
        Ok(())
    });
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_keydown<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    key_tag: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let tag = key_tag.try_to_string(env)?;

            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            if let Some(desc) = key_tag_to_key_descriptor(&tag) {
                let _ = event_loop.send(RuffleEvent::VirtualKeyEvent {
                    down: true,
                    key_descriptor: desc,
                });
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_keyup<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    key_tag: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let tag = key_tag.try_to_string(env)?;

            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            if let Some(desc) = key_tag_to_key_descriptor(&tag) {
                let _ = event_loop.send(RuffleEvent::VirtualKeyEvent {
                    down: false,
                    key_descriptor: desc,
                });
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

/// Attaches the current thread to the JVM and runs `f` with the JNI environment and the activity.
///
/// Note: The activity can't be taken from `ndk_context`, because since android-activity 0.6.1,
/// that holds the `Application` instead.
pub fn with_activity<T>(
    app: &AndroidApp,
    f: impl FnOnce(&mut Env, &JObject) -> T,
) -> jni::errors::Result<T> {
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };

    // This is a global reference, so it can only be borrowed, not wrapped as a local one.
    let activity_raw = app.activity_as_ptr() as jobject;

    vm.attach_current_thread(|env| {
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
        Ok(f(env, &activity))
    })
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_requestContextMenu<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::RequestContextMenu);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_runContextMenuCallback<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    index: jint,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::RunContextMenuCallback(index as usize));
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_clearContextMenu<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::ClearContextMenu);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_nativeInit<'local>(
    mut unowned_env: EnvUnowned<'local>,
    class: JClass<'local>,
    crash_callback: JObject<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> { native_init(env, &class, &crash_callback) })
        .resolve::<ThrowRuntimeExAndDefault>()
}

fn native_init(env: &mut Env, class: &JClass, crash_callback: &JObject) -> jni::errors::Result<()> {
    let crash_callback = env.new_global_ref(crash_callback)?;
    let jvm = env.get_java_vm()?;

    // v12: tee warn/error into trace.log as well as logcat, so
    // ruffle_core/AVM failures are captured in a sendable file.
    crate::trace::init_tee_logger(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("ruffle")
            .with_filter(
                android_logger::FilterBuilder::new()
                    .parse("warn,ruffle=info")
                    .build(),
            ),
    );

    panic::set_hook(Box::new(move |info| {
        let backtrace = Backtrace::new();
        let thread = thread::current();
        let thread = thread.name().unwrap_or("<unnamed>");
        let message = match info.payload().downcast_ref::<&'static str>() {
            Some(s) => *s,
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => &**s,
                None => "Box<Any>",
            },
        };

        let full = match info.location() {
            Some(location) => format!(
                "thread '{}' panicked at '{}': {}:{}\n{:?}",
                thread,
                message,
                location.file(),
                location.line(),
                backtrace
            ),
            None => format!(
                "thread '{}' panicked at '{}'\n{:?}",
                thread, message, backtrace
            ),
        };
        log::error!(target: "panic","{}", full);

        // Any exception already pending on this thread is stashed by the attachment while the
        // callback runs, and re-thrown afterwards, so java will still discover it on their own.
        let result = jvm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let java_message = env.new_string(full)?;
            env.call_method(
                &*crash_callback,
                jni_str!("onCrash"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[(&java_message).into()],
            )?;
            Ok(())
        });
        if let Err(e) = result {
            log::error!(target: "panic", "Failed to report crash to java: {}", e);
        }
    }));

    JavaInterface::init(env, class);
    Ok(())
}

fn get_loc_in_window(app: &AndroidApp) -> (i32, i32) {
    // no worky :(
    //ndk_glue::native_activity().show_soft_input(true);

    with_activity(app, JavaInterface::get_loc_in_window).unwrap()
}

fn get_view_size(app: &AndroidApp) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let size = with_activity(app, |env, activity| {
        let width = JavaInterface::get_surface_width(env, activity);
        let height = JavaInterface::get_surface_height(env, activity);
        (width, height)
    })?;

    Ok(size)
}

#[no_mangle]
fn android_main(app: AndroidApp) {
    log::info!("Starting android_main...");
    // Must happen before any reqwest client is built (e.g. by the navigator backend).
    let _ = rustls::crypto::ring::default_provider().install_default();
    run(app);
}
