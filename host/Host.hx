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
// Every step is trace()d (the shell writes trace.log to the app's
// external files dir) and recorded for an on-stage diagnostic overlay.
// The overlay is hidden by default so it never covers the game; it
// appears automatically if loading fails, and a long press (hold touch
// ~1.2s anywhere) toggles it manually for screenshots. It never
// intercepts mouse input.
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
import flash.net.URLRequest;
import flash.system.ApplicationDomain;
import flash.system.LoaderContext;
import flash.text.TextField;
import flash.text.TextFormat;

class Host extends Sprite {
    static inline var DEFAULT_GAME_URL = "http://jl.61.com/Client.swf";
    static inline var STAGE_W = 1200;
    static inline var STAGE_H = 660;
    static inline var OVERLAY_W = 640;
    static inline var LINE_H = 20;
    static inline var MAX_LINES = 15;
    static inline var MAX_LINE_CHARS = 92;

    var startTime:Int;
    var lines:Array<String> = [];
    var maxLines:Int = MAX_LINES;
    var overlayBg:Shape;
    var overlayFields:Array<TextField> = [];
    var gameLayer:Sprite;
    var lastProgressStep:Int = -1;
    // Diagnostic overlay: hidden unless loading fails or the user
    // long-presses to toggle it (see header comment).
    var overlayVisible:Bool = false;
    var pressStartTime:Int = -1;
    var pressToggled:Bool = false;
    static inline var LONG_PRESS_MS = 1200;

    static function main() {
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

        log("host start (jinglingpai shell 1.3-jlp)");

        if (stage != null) {
            begin();
        } else {
            addEventListener(Event.ADDED_TO_STAGE, function(_) begin());
        }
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
        var gameUrl = (gameOverride != null && gameOverride != "") ? gameOverride : DEFAULT_GAME_URL;

        var query:Array<String> = [];
        if (sign != null && sign != "") query.push("sign=" + StringTools.urlEncode(sign));
        if (sid != null && sid != "") query.push("sid=" + StringTools.urlEncode(sid));
        if (query.length > 0) {
            gameUrl += (gameUrl.indexOf("?") >= 0 ? "&" : "?") + query.join("&");
        }

        info.uncaughtErrorEvents.addEventListener(
            UncaughtErrorEvent.UNCAUGHT_ERROR, onUncaughtError);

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

    // Loading failures surface the overlay automatically: a clean
    // screen in normal play, diagnostics exactly when something broke.
    function logError(message:String) {
        overlayVisible = true;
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
        // trace() goes to the shell's trace.log on-device. Desktop
        // Ruffle renders trace() on screen, which would double-draw
        // over this overlay, so local mirror tests compile with
        // -D no_host_trace to silence it.
        #if !no_host_trace
        trace("host: " + line);
        #end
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
