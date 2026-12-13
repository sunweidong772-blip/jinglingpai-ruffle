// Jinglingpai host SWF (route A: local host + web-identity loading).
//
// This is the root movie of the shell. It ships inside the APK as
// assets/host.swf and is fed to the player as local bytes, so the first
// frame never depends on the network. The shell gives this movie the
// identity of the game's play page (http://jl.61.com/play.shtml, with
// the sign/sid flashvars in its URL query), and the host then loads the
// real game (Client.swf) the same way the web page does, passing
// sign/sid through as flashvars on the game URL.
//
// v6: before handing over to the game, the host pre-downloads the
// known startup resource set (about 8 MB: manifests, launcher, core
// DLLs, data/task packs) through the shell's navigator, which stores
// them in a persistent on-device HTTP cache with timeouts and
// retries. The game's own serial load chain then reads from cache
// instead of stalling on the slow official site file by file (v5
// hung at the game's 9/11 loading screen). Pre-download shows real
// progress, runs 5 files in parallel, retries a failed file once,
// then skips it -- it can never block entry for good: a skip button
// and a watchdog both hand over to the game regardless. Resources
// are fetched from the official site at runtime into the cache;
// nothing game-related ships in the APK.
//
// v7: the pre-download set also covers the main-city pack (about
// 13-16 MB total): the UI resource packs, the central plaza map,
// and the game's own "common panels" modules (the head of
// cache_modules.xml inside data.bin, verified on the official
// site). Entering the city no longer fetches those one by one.
// The remaining ~650 modules are filled in afterwards by the
// shell's background downloader (Kotlin side), which parses the
// module list from the cached data.bin at runtime.
//
// v10 (network-direct): cache-hit delivery hung the load chain
// even with pacing (v8/v9 poster screen), while plain network
// delivery entered the city (v6). The navigator therefore never
// serves from cache, which makes pre-download pointless -- it
// would only burn bandwidth competing with the game's own load
// chain. The host now hands over to the game immediately; the
// preload code below is kept (unreached) for a possible return
// to cache delivery, and the on-device cache is left untouched.
//
// Every step is trace()d (the shell writes trace.log to the app's
// external files dir) and recorded for an on-stage diagnostic overlay.
// The overlay NEVER shows on its own -- not at startup, not on error;
// only a long press (hold touch ~1.2s anywhere) toggles it manually
// for screenshots. It never intercepts mouse input. Normal play is
// a clean screen with zero diagnostic letters.
//
// Careful with trace(): Haxe's default trace handler (flash.Boot)
// draws every line on stage in a TextField with a "file:line:"
// prefix, bypassing the overlay logic entirely -- that is what kept
// a screenful of letters over the game in v3/v4 even with the
// overlay hidden. main() therefore replaces haxe.Log.trace with a
// forwarder to the AS3 global trace(), which the shell's log
// backend writes to trace.log and nothing draws on screen.
//
// The host also pins the stage scale mode to SHOW_ALL (whole 1200x660
// stage visible, letterboxed). The game sets NO_BORDER, which on a
// wide phone screen fills the width and crops the top/bottom of the
// stage (the register/password row was cut in half on-device). The
// web page embeds the game at exactly 1200x660 so this never showed
// there. The pin is re-asserted every frame in case the game sets it
// again after loading.
//
// Build (CI does this; see .github/workflows/build-jinglingpai.yml):
//   haxe -main Host -cp host -swf app/src/main/assets/host.swf \
//        -swf-version 14 -D swf-header=1200:660:24:101418
//
// Written from scratch for this shell; architecture follows the
// publicly observable pattern of local-host Flash game shells.

import flash.display.Loader;
import flash.display.Shape;
import flash.display.Sprite;
import flash.display.StageScaleMode;
import flash.events.Event;
import flash.events.IOErrorEvent;
import flash.events.MouseEvent;
import flash.events.ProgressEvent;
import flash.events.SecurityErrorEvent;
import flash.events.UncaughtErrorEvent;
import flash.net.URLLoader;
import flash.net.URLLoaderDataFormat;
import flash.net.URLRequest;
import flash.system.ApplicationDomain;
import flash.system.LoaderContext;
import flash.text.TextField;
import flash.text.TextFormat;
import flash.text.TextFormatAlign;

class Host extends Sprite {
    static inline var DEFAULT_GAME_URL = "http://jl.61.com/Client.swf";
    static inline var STAGE_W = 1200;
    static inline var STAGE_H = 660;
    static inline var OVERLAY_W = 640;
    static inline var LINE_H = 20;
    static inline var MAX_LINES = 15;
    static inline var MAX_LINE_CHARS = 92;

    // Pre-download tuning.
    static inline var PRELOAD_CONCURRENCY = 5;
    static inline var PRELOAD_WATCHDOG_MS = 240000;
    static inline var BAR_W = 620;
    static inline var BAR_H = 18;

    var startTime:Int;
    var lines:Array<String> = [];
    var maxLines:Int = MAX_LINES;
    var overlayBg:Shape;
    var overlayFields:Array<TextField> = [];
    var gameLayer:Sprite;
    var lastProgressStep:Int = -1;
    // Diagnostic overlay: hidden always; only the user's long press
    // toggles it (see header comment).
    var overlayVisible:Bool = false;
    var pressStartTime:Int = -1;
    var pressToggled:Bool = false;
    static inline var LONG_PRESS_MS = 1200;

    // Pre-download state.
    var gameUrl:String;
    var baseOrigin:String;
    var preloadPanel:Sprite;
    var preloadTitle:TextField;
    var preloadStatus:TextField;
    var preloadFile:TextField;
    var preloadSkip:TextField;
    var barFill:Shape;
    var preloadQueue:Array<String> = [];
    var preloadTotal:Int = 0;
    var preloadDone:Int = 0;
    var preloadFailed:Int = 0;
    var preloadActive:Int = 0;
    var preloadFinished:Bool = false;
    var preloadStartTime:Int = 0;
    var bytesDone:Float = 0;
    var bytesTotalEst:Float = 0;
    var activeBytes:Map<String, Float> = new Map();
    var activeTotals:Map<String, Float> = new Map();
    var retried:Map<String, Bool> = new Map();
    var manifestPending:Int = 0;
    var blitzText:String = null;
    var versionText:String = null;

    static function main() {
        // Route trace() to the AS3 global trace (shell trace.log file)
        // instead of Haxe's default on-stage TextField. Guarded: if
        // the global is somehow unavailable, drop the line rather
        // than break startup -- the overlay copy is still recorded.
        haxe.Log.trace = function(v:Dynamic, ?pos:haxe.PosInfos) {
            try {
                flash.Lib.trace(Std.string(v));
            } catch (e:Dynamic) {}
        };
        flash.Lib.current.addChild(new Host());
    }

    public function new() {
        super();
        startTime = flash.Lib.getTimer();

        // Background: the very first frame must already show something,
        // even with no network at all.
        var bg = new Shape();
        bg.graphics.beginFill(0x101418);
        bg.graphics.drawRect(0, 0, STAGE_W, STAGE_H);
        bg.graphics.endFill();
        addChild(bg);

        gameLayer = new Sprite();
        addChild(gameLayer);

        buildPreloadPanel();

        overlayBg = new Shape();
        addChild(overlayBg);

        // One TextField per line, positioned explicitly: multiline
        // TextField layout (leading, shrink-clearing) is unreliable in
        // Ruffle's text renderer, and this overlay must stay readable
        // in a phone screenshot.
        var format = new TextFormat("_sans", 14, 0xFFFFFF);
        for (i in 0...MAX_LINES) {
            var field = new TextField();
            field.x = 14;
            field.y = 10 + i * LINE_H;
            field.width = OVERLAY_W - 12;
            field.height = LINE_H;
            field.multiline = false;
            field.wordWrap = false;
            field.selectable = false;
            field.mouseEnabled = false;
            field.defaultTextFormat = format;
            field.visible = false;
            overlayFields.push(field);
            addChild(field);
        }

        log("host start (jinglingpai shell 1.10-jlp)");

        if (stage != null) {
            begin();
        } else {
            addEventListener(Event.ADDED_TO_STAGE, function(_) begin());
        }
    }

    function makeField(x:Float, y:Float, w:Float, size:Int, color:Int,
                       align:String):TextField {
        var field = new TextField();
        field.x = x;
        field.y = y;
        field.width = w;
        field.height = size + 12;
        field.multiline = false;
        field.wordWrap = false;
        field.selectable = false;
        field.mouseEnabled = false;
        var format = new TextFormat("_sans", size, color);
        format.align = switch (align) {
            case "center": TextFormatAlign.CENTER;
            case "right": TextFormatAlign.RIGHT;
            default: TextFormatAlign.LEFT;
        };
        field.defaultTextFormat = format;
        return field;
    }

    function buildPreloadPanel() {
        preloadPanel = new Sprite();
        var cx = STAGE_W / 2;
        var top = 250.0;

        preloadTitle = makeField(cx - BAR_W / 2, top, BAR_W, 26, 0xFFFFFF, "center");
        preloadTitle.text = "正在准备游戏资源";
        preloadPanel.addChild(preloadTitle);

        var barBg = new Shape();
        barBg.graphics.beginFill(0x2A3440);
        barBg.graphics.drawRoundRect(cx - BAR_W / 2, top + 52, BAR_W, BAR_H, 8, 8);
        barBg.graphics.endFill();
        preloadPanel.addChild(barBg);

        barFill = new Shape();
        preloadPanel.addChild(barFill);

        preloadStatus = makeField(cx - BAR_W / 2, top + 82, BAR_W, 18, 0xC8D4E0, "center");
        preloadPanel.addChild(preloadStatus);

        preloadFile = makeField(cx - BAR_W / 2, top + 112, BAR_W, 14, 0x7E8FA3, "center");
        preloadPanel.addChild(preloadFile);

        preloadSkip = makeField(cx + BAR_W / 2 - 120, top + 150, 120, 16, 0x9FB4CC, "right");
        preloadSkip.text = "跳过 >>";
        preloadSkip.mouseEnabled = true;
        preloadSkip.addEventListener(MouseEvent.CLICK, function(_) {
            log("preload skipped by user");
            finishPreload();
        });
        preloadPanel.addChild(preloadSkip);

        preloadPanel.visible = false;
        addChild(preloadPanel);
    }

    function begin() {
        var info = flash.Lib.current.loaderInfo;
        log("identity url: " + info.url);
        log("stage: " + stage.stageWidth + "x" + stage.stageHeight);

        // Pin SHOW_ALL now and re-assert every frame (low priority so
        // this runs after the game's own frame handlers and wins).
        assertScaleMode();
        addEventListener(Event.ENTER_FRAME, onEnterFrame, false, -100);
        // Long-press anywhere toggles the diagnostic overlay. Capture
        // phase on the stage sees every press; nothing is stopped or
        // prevented, so game input is unaffected.
        stage.addEventListener(MouseEvent.MOUSE_DOWN, onStageMouseDown, true);
        stage.addEventListener(MouseEvent.MOUSE_UP, onStageMouseUp, true);

        var params:Dynamic = info.parameters;
        var sign:String = params != null ? Reflect.field(params, "sign") : null;
        var sid:String = params != null ? Reflect.field(params, "sid") : null;
        log("sign: " + describeParam(sign));
        log("sid: " + describeParam(sid));

        // Optional override, used only for local mirror testing; the
        // shell never sets it, so on-device this is always the default.
        var gameOverride:String = params != null ? Reflect.field(params, "game") : null;
        gameUrl = (gameOverride != null && gameOverride != "") ? gameOverride : DEFAULT_GAME_URL;

        var query:Array<String> = [];
        if (sign != null && sign != "") query.push("sign=" + StringTools.urlEncode(sign));
        if (sid != null && sid != "") query.push("sid=" + StringTools.urlEncode(sid));
        if (query.length > 0) {
            gameUrl += (gameUrl.indexOf("?") >= 0 ? "&" : "?") + query.join("&");
        }

        info.uncaughtErrorEvents.addEventListener(
            UncaughtErrorEvent.UNCAUGHT_ERROR, onUncaughtError);

        // Origin (scheme://host/) that startup resources hang off.
        baseOrigin = originOf(gameUrl);
        // v10 network-direct: no pre-download (the navigator
        // never serves from cache, so warming it only competes
        // for bandwidth). Hand over to the game immediately,
        // like the v6 first run that entered the city.
        preloadFinished = true;
        log("preload disabled (v10 network-direct); loading game directly");
        loadGame(gameUrl);
    }

    function originOf(url:String):String {
        var schemeEnd = url.indexOf("://");
        if (schemeEnd < 0) return "http://jl.61.com/";
        var pathStart = url.indexOf("/", schemeEnd + 3);
        if (pathStart < 0) return url + "/";
        return url.substr(0, pathStart + 1);
    }

    // ---- Pre-download of the startup resource set -------------------

    function startPreload() {
        preloadStartTime = flash.Lib.getTimer();
        preloadPanel.visible = true;
        preloadStatus.text = "正在读取资源清单...";
        log("preload: fetching manifests from " + baseOrigin);
        // Phase A: the two manifests that decide the rest of the list.
        // Both go through the shell cache like everything else; on a
        // warm cache this returns almost instantly.
        manifestPending = 2;
        fetchText(baseOrigin + "config/blitz.xml", function(text) {
            blitzText = text;
            manifestArrived();
        });
        fetchText(baseOrigin + "version/zzz_config.txt", function(text) {
            versionText = text;
            manifestArrived();
        });
    }

    function fetchText(url:String, done:String->Void) {
        var loader = new URLLoader();
        loader.dataFormat = URLLoaderDataFormat.TEXT;
        var finished = false;
        var finish = function(text:String) {
            if (finished) return;
            finished = true;
            done(text);
        };
        loader.addEventListener(Event.COMPLETE, function(_) {
            finish(loader.data != null ? Std.string(loader.data) : null);
        });
        loader.addEventListener(IOErrorEvent.IO_ERROR, function(e:IOErrorEvent) {
            log("preload manifest failed: " + url + " (" + e.text + ")");
            finish(null);
        });
        loader.addEventListener(SecurityErrorEvent.SECURITY_ERROR,
            function(e:SecurityErrorEvent) {
                log("preload manifest security error: " + url);
                finish(null);
            });
        try {
            loader.load(new URLRequest(url));
        } catch (e:Dynamic) {
            finish(null);
        }
    }

    function manifestArrived() {
        if (preloadFinished) return;
        manifestPending--;
        if (manifestPending > 0) return;
        buildPreloadList();
        preloadTotal = preloadQueue.length;
        bytesTotalEst = 0;
        for (path in preloadQueue) bytesTotalEst += estimateSize(path);
        log("preload: " + preloadTotal + " files, about " +
            mb(bytesTotalEst) + " MB");
        updatePreloadUi();
        pumpPreload();
    }

    function buildPreloadList() {
        var seen = new Map<String, Bool>();
        var list:Array<String> = [];
        var add = function(path:String) {
            if (path == null || path == "" || seen.exists(path)) return;
            seen.set(path, true);
            list.push(path);
        };
        // Manifests first (already fetched above; cache hits), then
        // the entry SWF and the known startup set.
        add("config/blitz.xml");
        add("version/zzz_config.txt");
        if (versionText != null) {
            var v = StringTools.trim(versionText);
            if (v != "") add("version/version" + v + ".swf");
        }
        add("config/server.xml");
        add("Client.swf");
        add("resource/start.swf");
        add("resource/banner.swf");
        add("dll/logo.swf");
        // DLLs and packs named by blitz.xml (dll/launcher/battledll
        // items). The ~80 configall XMLs are deliberately left to
        // on-demand caching; they are not needed to reach login.
        if (blitzText != null) {
            var re = ~/path="([^"]+)"/g;
            var rest = blitzText;
            while (re.match(rest)) {
                var path = re.matched(1);
                if (StringTools.startsWith(path, "dll/")) {
                    add(path);
                } else if (path == "data.bin" || path == "task.bin") {
                    // blitz.xml names the packs bare; the site serves
                    // them under resource/. Fetch both spellings --
                    // whichever the game asks for will be cached, the
                    // other is skipped on failure.
                    add("resource/" + path);
                    add(path);
                }
                rest = re.matchedRight();
            }
        } else {
            // Manifest unavailable: fall back to the known set.
            for (path in [
                "dll/TaomeeCoreDLL.swf", "dll/ClientCoreDLL.swf",
                "dll/ClientAppDLL.swf", "dll/ClientNetDLL.swf",
                "dll/ClientLauncher.swf", "dll/ClientBattleDLL.swf",
                "resource/data.bin", "resource/task.bin"
            ]) add(path);
        }
        // v7 main-city pack: UI resource packs, central plaza map,
        // and the common panels the city opens right away (head of
        // the game's cache_modules.xml "common panels" list; paths
        // and sizes verified on the official site 2026-12-12). Only
        // names live here -- the files themselves are fetched from
        // the official site into the on-device cache at runtime.
        for (path in [
            "resource/asset.swf", "resource/background.swf",
            "resource/surface.swf", "resource/tips.swf",
            "resource/window.swf", "resource/map/swf/1.swf"
        ]) add(path);
        for (name in [
            "TopIconModule", "RightIconModule", "UserModule",
            "MenuModule", "HintModule", "InfoModule", "ChatModule",
            "BuffModule", "PetModule", "SpecialTaticModule",
            "BattleModule", "BattleResultModule", "BattleVSModule",
            "EatExpModule", "MapModule", "MailModule",
            "MarketModule", "MessageModule", "ActivityModule",
            "OnlineAwardModule", "ThankSignModule", "ArenaModule",
            "LoginRewardModule"
        ]) add("dll/module/" + name + ".swf");
        preloadQueue = list;
    }

    function estimateSize(path:String):Float {
        // Measured on the official site 2026-12-12; only used for the
        // progress denominator until real totals arrive.
        return switch (path) {
            case "Client.swf": 28296;
            case "config/blitz.xml": 14973;
            case "version/zzz_config.txt": 10;
            case "config/server.xml": 452;
            case "resource/start.swf": 859266;
            case "resource/banner.swf": 191962;
            case "dll/ClientLauncher.swf": 260832;
            case "dll/ClientAppDLL.swf": 1451415;
            case "dll/ClientNetDLL.swf": 708878;
            case "dll/ClientBattleDLL.swf": 2377730;
            case "resource/data.bin": 1271393;
            case "resource/task.bin": 482275;
            case "resource/asset.swf": 116486;
            case "resource/background.swf": 175118;
            case "resource/surface.swf": 160765;
            case "resource/tips.swf": 326454;
            case "resource/window.swf": 21117;
            case "resource/map/swf/1.swf": 2145709;
            default:
                StringTools.startsWith(path, "dll/module/")
                    ? 200000 : 300000;
        }
    }

    function pumpPreload() {
        if (preloadFinished) return;
        while (preloadActive < PRELOAD_CONCURRENCY && preloadQueue.length > 0) {
            var path = preloadQueue.shift();
            preloadActive++;
            preloadOne(path);
        }
        if (preloadActive == 0 && preloadQueue.length == 0) {
            finishPreload();
        }
    }

    function preloadOne(path:String) {
        var url = baseOrigin + path;
        var loader = new URLLoader();
        loader.dataFormat = URLLoaderDataFormat.BINARY;
        activeBytes.set(path, 0);
        var settled = false;
        var settle = function(ok:Bool, size:Float) {
            if (settled || preloadFinished) return;
            settled = true;
            preloadActive--;
            activeBytes.remove(path);
            activeTotals.remove(path);
            if (ok) {
                preloadDone++;
                bytesDone += size;
            } else if (!retried.exists(path)) {
                // One host-level retry on top of the fetcher's own;
                // after that, skip -- the game will fetch on demand
                // through the same cache when it actually needs it.
                retried.set(path, true);
                log("preload retry: " + path);
                preloadQueue.unshift(path);
            } else {
                preloadFailed++;
                log("preload skipped (failed): " + path);
            }
            updatePreloadUi();
            pumpPreload();
        };
        loader.addEventListener(ProgressEvent.PROGRESS, function(e:ProgressEvent) {
            activeBytes.set(path, e.bytesLoaded);
            if (e.bytesTotal > 0) activeTotals.set(path, e.bytesTotal);
            preloadFile.text = path;
            updatePreloadUi();
        });
        loader.addEventListener(Event.COMPLETE, function(_) {
            var size = activeTotals.exists(path)
                ? activeTotals.get(path)
                : estimateSize(path);
            log("preload ok: " + path + " (" + Std.int(size) + " bytes)");
            settle(true, size);
        });
        loader.addEventListener(IOErrorEvent.IO_ERROR, function(e:IOErrorEvent) {
            log("preload failed: " + path + " (" + e.text + ")");
            settle(false, 0);
        });
        loader.addEventListener(SecurityErrorEvent.SECURITY_ERROR,
            function(e:SecurityErrorEvent) {
                log("preload security error: " + path);
                settle(false, 0);
            });
        try {
            loader.load(new URLRequest(url));
        } catch (e:Dynamic) {
            settle(false, 0);
        }
    }

    function mb(bytes:Float):String {
        return Std.string(Math.round(bytes / 104857.6) / 10);
    }

    function updatePreloadUi() {
        if (preloadFinished) return;
        var active:Float = 0;
        for (v in activeBytes) active += v;
        var shown = bytesDone + active;
        var total = bytesTotalEst;
        if (shown > total) total = shown;
        var frac = total > 0 ? shown / total : 0;
        if (frac > 1) frac = 1;
        var cx = STAGE_W / 2;
        barFill.graphics.clear();
        barFill.graphics.beginFill(0x3E9BE9);
        barFill.graphics.drawRoundRect(
            cx - BAR_W / 2, 302, Math.max(10, BAR_W * frac), BAR_H, 8, 8);
        barFill.graphics.endFill();
        preloadStatus.text = mb(shown) + " MB / " + mb(total) + " MB · 已完成 " +
            preloadDone + "/" + preloadTotal +
            (preloadFailed > 0 ? "（" + preloadFailed + " 个跳过）" : "");
    }

    function finishPreload() {
        if (preloadFinished) return;
        preloadFinished = true;
        preloadPanel.visible = false;
        log("preload done: " + preloadDone + "/" + preloadTotal +
            " ok, " + preloadFailed + " skipped, " +
            Std.int((flash.Lib.getTimer() - preloadStartTime) / 100) / 10 + "s");
        loadGame(gameUrl);
    }

    // Keep the whole 1200x660 stage visible (letterboxed) instead of
    // the game's NO_BORDER fill-and-crop. Logged on change so trace.log
    // shows what the game tried to set.
    function assertScaleMode() {
        if (stage == null) return;
        if (stage.scaleMode != StageScaleMode.SHOW_ALL) {
            log("scaleMode " + Std.string(stage.scaleMode) + " -> showAll (pin)");
            stage.scaleMode = StageScaleMode.SHOW_ALL;
        }
        // "" is AS3's centered align; cast because Haxe's externs type
        // align as StageAlign, which has no center constant.
        if (cast(stage.align, String) != "") {
            log("align '" + Std.string(stage.align) + "' -> '' (pin)");
            stage.align = cast "";
        }
    }

    function onEnterFrame(_) {
        assertScaleMode();
        // Pre-download watchdog: never let preparation block entry
        // for good, whatever the network does.
        if (!preloadFinished && preloadStartTime > 0 &&
            flash.Lib.getTimer() - preloadStartTime > PRELOAD_WATCHDOG_MS) {
            log("preload watchdog: handing over to game anyway");
            finishPreload();
        }
        if (pressStartTime >= 0 && !pressToggled &&
            flash.Lib.getTimer() - pressStartTime >= LONG_PRESS_MS) {
            pressToggled = true;
            overlayVisible = !overlayVisible;
            log("overlay " + (overlayVisible ? "shown" : "hidden") +
                " (long press)");
            renderOverlay();
        }
    }

    function onStageMouseDown(_) {
        pressStartTime = flash.Lib.getTimer();
        pressToggled = false;
    }

    function onStageMouseUp(_) {
        pressStartTime = -1;
    }

    // Errors go to trace.log (and the recorded overlay lines) only.
    // The overlay never pops up on its own, error or not; long-press
    // is the single way to see it.
    function logError(message:String) {
        log(message);
    }

    function loadGame(gameUrl:String) {
        log("loading game: " + gameUrl);
        var loader = new Loader();
        var cli = loader.contentLoaderInfo;
        cli.addEventListener(Event.OPEN, function(_) log("game load: open"));
        cli.addEventListener(ProgressEvent.PROGRESS, onProgress);
        cli.addEventListener(Event.INIT, function(_) log("game load: init"));
        cli.addEventListener(Event.COMPLETE, function(_) onGameComplete(loader));
        cli.addEventListener(IOErrorEvent.IO_ERROR, function(e:IOErrorEvent)
            logError("ERROR io: " + e.text));
        cli.addEventListener(SecurityErrorEvent.SECURITY_ERROR, function(e:SecurityErrorEvent)
            logError("ERROR security: " + e.text));
        cli.uncaughtErrorEvents.addEventListener(
            UncaughtErrorEvent.UNCAUGHT_ERROR, onUncaughtError);

        // Child application domain: the game's classes stay separate
        // from the host's, like a web page embedding the game.
        var context = new LoaderContext(
            false,
            new ApplicationDomain(ApplicationDomain.currentDomain),
            null);
        gameLayer.addChild(loader);
        try {
            loader.load(new URLRequest(gameUrl), context);
        } catch (e:Dynamic) {
            logError("ERROR load threw: " + Std.string(e));
        }
    }

    function onProgress(e:ProgressEvent) {
        if (e.bytesTotal <= 0) return;
        var step = Std.int(e.bytesLoaded * 4 / e.bytesTotal);
        if (step != lastProgressStep) {
            lastProgressStep = step;
            log("game load: " + e.bytesLoaded + "/" + e.bytesTotal + " bytes");
        }
    }

    function onGameComplete(loader:Loader) {
        var cli = loader.contentLoaderInfo;
        log("game loaded: " + cli.bytesLoaded + " bytes, " +
            cli.width + "x" + cli.height + " @ " + cli.frameRate + "fps");
        log("handing over to game; further loading is the game's own UI");
    }

    function onUncaughtError(e:UncaughtErrorEvent) {
        logError("ERROR uncaught: " + Std.string(e.error));
    }

    function describeParam(value:String):String {
        if (value == null) return "(missing)";
        if (value == "") return "(empty)";
        var head = value.length > 6 ? value.substr(0, 6) + "..." : value;
        return head + " (len " + value.length + ")";
    }

    function log(message:String) {
        var elapsed = (flash.Lib.getTimer() - startTime) / 1000;
        var line = "[" + Math.round(elapsed * 10) / 10 + "s] " + message;
        lines.push(line);
        // trace() is forwarded to the AS3 global trace by the handler
        // installed in main(): file only, never drawn on stage.
        trace("host: " + line);
        renderOverlay();
    }

    function renderOverlay() {
        if (!overlayVisible) {
            for (field in overlayFields) {
                field.text = "";
                field.visible = false;
            }
            overlayBg.graphics.clear();
            return;
        }
        var shown = lines.length > maxLines
            ? lines.slice(lines.length - maxLines)
            : lines;
        for (i in 0...overlayFields.length) {
            var field = overlayFields[i];
            if (i < shown.length) {
                var text = shown[i];
                if (text.length > MAX_LINE_CHARS) {
                    text = text.substr(0, MAX_LINE_CHARS - 3) + "...";
                }
                field.text = text;
                field.visible = true;
            } else {
                field.text = "";
                field.visible = false;
            }
        }
        var h = shown.length * LINE_H + 12;
        overlayBg.graphics.clear();
        overlayBg.graphics.beginFill(0x000000, 0.55);
        overlayBg.graphics.drawRect(6, 6, OVERLAY_W, h);
        overlayBg.graphics.endFill();
    }
}
