import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const NVDESK_BUS = 'io.github.hmerritt.Nvdesk';
const COMPANION_BUS = 'io.github.hmerritt.Nvdesk.Gnome';
const NVDESK_PATH = '/io/github/hmerritt/Nvdesk';
const SHADER_STARTUP_TIMEOUT_MS = 5000;

const NvdeskXml = `<node>
  <interface name="io.github.hmerritt.Nvdesk1">
    <method name="GetSnapshot"><arg type="s" direction="out"/></method>
    <method name="NextBackground"/>
    <method name="ReloadSettings"/>
    <method name="OpenSettings"/>
    <method name="CheckForUpdates"/>
    <method name="Exit"/>
    <method name="ReportRendererStatus">
      <arg type="t" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
    </method>
    <signal name="SnapshotChanged"><arg type="s"/></signal>
  </interface>
</node>`;

const NvdeskProxy = Gio.DBusProxy.makeProxyWrapper(NvdeskXml);

const shaderEffectClasses = new Map();
let shaderEffectTypeSerial = 0;

function getNvdeskShaderEffectClass(core) {
    if (typeof core !== 'string' || core.trim() === '')
        throw new Error('GNOME shader source must be a non-empty string');
    const cached = shaderEffectClasses.get(core);
    if (cached)
        return cached;

    const shaderCore = core;
    const typeName = `NvdeskShaderEffect${++shaderEffectTypeSerial}`;
    const NvdeskShaderEffect = GObject.registerClass({
        GTypeName: typeName,
        Signals: {
            'first-frame': {},
            'paint-error': {param_types: [GObject.TYPE_STRING]},
        },
    }, class NvdeskShaderEffect extends Shell.GLSLEffect {
        _init(colorSpace) {
            super._init();
            this._colorSpace = colorSpace;
            this._time = this.get_uniform_location('nvdesk_time_seconds');
            this._frame = this.get_uniform_location('nvdesk_frame_index');
            this._mouseEnabled = this.get_uniform_location('nvdesk_mouse_enabled');
            this._resolution = this.get_uniform_location('nvdesk_resolution');
            this._mouse = this.get_uniform_location('nvdesk_mouse');
            this._srgb = this.get_uniform_location('nvdesk_color_space_srgb');
        }

        vfunc_build_pipeline() {
            const declarations = `
uniform float nvdesk_time_seconds;
uniform float nvdesk_frame_index;
uniform float nvdesk_mouse_enabled;
uniform vec4 nvdesk_resolution;
uniform vec4 nvdesk_mouse;
uniform float nvdesk_color_space_srgb;
${shaderCore}
vec3 nvdesk_linear_to_srgb(vec3 value) {
    vec3 low = value * 12.92;
    vec3 high = 1.055 * pow(max(value, vec3(0.0)), vec3(1.0 / 2.4)) - vec3(0.055);
    return vec3(
        value.r <= 0.0031308 ? low.r : high.r,
        value.g <= 0.0031308 ? low.g : high.g,
        value.b <= 0.0031308 ? low.b : high.b
    );
}`;
            const code = `
vec2 nvdesk_size = max(nvdesk_resolution.xy, vec2(1.0));
vec2 nvdesk_coord = floor(cogl_tex_coord_in[0].xy * nvdesk_size) + vec2(0.5);
NvdeskUniforms nvdesk_values = NvdeskUniforms(
    nvdesk_time_seconds,
    max(nvdesk_frame_index, 0.0),
    max(nvdesk_mouse_enabled, 0.0),
    0.0,
    nvdesk_resolution,
    nvdesk_mouse
);
vec4 nvdesk_result = nvdesk_main(nvdesk_coord, nvdesk_values);
if (nvdesk_color_space_srgb > 0.5)
    nvdesk_result.rgb = nvdesk_linear_to_srgb(nvdesk_result.rgb);
cogl_color_out = nvdesk_result;`;
            this.add_glsl_snippet(Cogl.SnippetHook.FRAGMENT, declarations, code, true);
        }

        vfunc_paint_target(...args) {
            let result;
            try {
                result = super.vfunc_paint_target(...args);
            } catch (error) {
                if (!this._paintFailed) {
                    this._paintFailed = true;
                    this.emit('paint-error', error.message ?? String(error));
                }
                return undefined;
            }
            if (!this._paintedFirstFrame) {
                this._paintedFirstFrame = true;
                this.emit('first-frame');
            }
            return result;
        }

        update(timeSeconds, frame, mouseEnabled, width, height, mouseX, mouseY) {
            this.set_uniform_float(this._time, 1, [timeSeconds]);
            this.set_uniform_float(this._frame, 1, [frame]);
            this.set_uniform_float(this._mouseEnabled, 1, [mouseEnabled ? 1 : 0]);
            this.set_uniform_float(this._resolution, 4, [width, height, 0, 0]);
            this.set_uniform_float(this._mouse, 4, [mouseX, mouseY, 0, 0]);
            this.set_uniform_float(this._srgb, 1, [this._colorSpace === 'srgb' ? 1 : 0]);
            this.queue_repaint();
        }
    });
    shaderEffectClasses.set(core, NvdeskShaderEffect);
    return NvdeskShaderEffect;
}

const NvdeskIndicator = GObject.registerClass(
class NvdeskIndicator extends PanelMenu.Button {
    _init(extension) {
        super._init(0.0, 'Nvdesk');
        this._extension = extension;
        this.add_child(new St.Icon({
            icon_name: 'preferences-desktop-wallpaper-symbolic',
            style_class: 'system-status-icon',
        }));
        this._stats = new PopupMenu.PopupMenuItem('Nvdesk is connecting…', {reactive: false});
        this.menu.addMenuItem(this._stats);
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._next = this._action('Next Background', 'NextBackground');
        this._reload = this._action('Reload Settings', 'ReloadSettings');
        this._settings = this._action('Settings', 'OpenSettings');
        this._updates = this._action('Check for Updates', 'CheckForUpdates');
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._exit = this._action('Exit', 'Exit');
    }

    _action(label, method) {
        const item = new PopupMenu.PopupMenuItem(label);
        item.connect('activate', () => this._extension.call(method));
        this.menu.addMenuItem(item);
        return item;
    }

    update(snapshot) {
        const stats = snapshot.statistics;
        const mode = snapshot.mode === 'shader'
            ? `Shader: ${snapshot.shader?.name ?? 'unknown'}`
            : snapshot.mode === 'image' ? 'Mode: Images' : 'Mode: Inactive';
        this._stats.label.text = [
            mode,
            `Image timer: ${stats.imageTimer}`,
            `Remote refresh: ${stats.remoteUpdateTimer}`,
            `Images: ${stats.imageCount} · Shown: ${stats.shown} · Skipped: ${stats.skipped}`,
            `Running: ${stats.runningDuration}`,
            `Updates: ${stats.appUpdateStatus ?? 'Unknown'}`,
        ].join('\n');
        this._next.setSensitive(snapshot.mode === 'image');
    }
});

export default class NvdeskExtension extends Extension {
    enable() {
        this._proxy = null;
        this._imageActor = null;
        this._shaderActor = null;
        this._shaderEffect = null;
        this._rendererGeneration = 0;
        this._frameSource = 0;
        this._shaderStartupSource = 0;
        this._shaderFailureSource = 0;
        this._shaderFirstFrameId = 0;
        this._shaderPaintErrorId = 0;
        this._frame = 0;
        this._snapshot = null;
        this._indicator = null;
        this._ownerId = Gio.bus_own_name(
            Gio.BusType.SESSION,
            COMPANION_BUS,
            Gio.BusNameOwnerFlags.NONE,
            null,
            null,
            null
        );
        this._watchId = Gio.bus_watch_name(
            Gio.BusType.SESSION,
            NVDESK_BUS,
            Gio.BusNameWatcherFlags.NONE,
            () => this._connectProxy(),
            () => this._serviceVanished()
        );
        this._monitorsChangedId = Main.layoutManager.connect(
            'monitors-changed',
            () => this._applySnapshot(this._snapshot, true)
        );
    }

    disable() {
        if (this._watchId) Gio.bus_unwatch_name(this._watchId);
        if (this._ownerId) Gio.bus_unown_name(this._ownerId);
        if (this._monitorsChangedId)
            Main.layoutManager.disconnect(this._monitorsChangedId);
        this._watchId = 0;
        this._ownerId = 0;
        this._monitorsChangedId = 0;
        this._disconnectProxy();
        this._clearActors();
        this._destroyIndicator();
    }

    call(method) {
        if (!this._proxy) return;
        const remote = this._proxy[`${method}Remote`];
        if (remote) remote.call(this._proxy, () => {});
    }

    _connectProxy() {
        this._disconnectProxy();
        this._proxy = new NvdeskProxy(
            Gio.DBus.session,
            NVDESK_BUS,
            NVDESK_PATH,
            (proxy, error) => {
                if (error) {
                    console.error(`Nvdesk: failed to connect: ${error.message}`);
                    return;
                }
                this._snapshotSignalId = proxy.connectSignal(
                    'SnapshotChanged',
                    (_proxy, _sender, [json]) => this._consumeSnapshot(json)
                );
                proxy.GetSnapshotRemote((result, callError) => {
                    if (callError) console.error(`Nvdesk: GetSnapshot failed: ${callError.message}`);
                    else this._consumeSnapshot(result[0]);
                });
            }
        );
    }

    _disconnectProxy() {
        if (this._proxy && this._snapshotSignalId)
            this._proxy.disconnectSignal(this._snapshotSignalId);
        this._snapshotSignalId = 0;
        this._proxy = null;
    }

    _serviceVanished() {
        this._disconnectProxy();
        this._snapshot = null;
        this._clearActors();
        this._destroyIndicator();
    }

    _consumeSnapshot(json) {
        let snapshot;
        try {
            snapshot = JSON.parse(json);
            if (snapshot.version !== 1) throw new Error(`unsupported snapshot version ${snapshot.version}`);
        } catch (error) {
            console.error(`Nvdesk: invalid snapshot: ${error.message}`);
            return;
        }
        this._snapshot = snapshot;
        this._applySnapshot(snapshot);
    }

    _applySnapshot(snapshot, forceRendererRebuild = false) {
        if (!snapshot) return;
        try {
            this._applyRendererSnapshot(snapshot, forceRendererRebuild);
        } catch (error) {
            const detail = error.message ?? String(error);
            console.error(`Nvdesk: failed to apply ${snapshot.mode} renderer: ${detail}`);
            if (snapshot.mode === 'shader') {
                this._report(snapshot.rendererGeneration, 'error', detail);
                this._destroyShader();
            }
        }
        try {
            this._syncIndicator(snapshot);
        } catch (error) {
            const detail = error.message ?? String(error);
            console.error(`Nvdesk: failed to update panel indicator: ${detail}`);
            this._destroyIndicator();
        }
    }

    _applyRendererSnapshot(snapshot, forceRendererRebuild) {
        if (snapshot.mode === 'inactive') {
            this._clearActors();
            return;
        }
        this._ensureImage(snapshot.imageUri);
        if (snapshot.mode === 'shader' && snapshot.shader)
            this._ensureShader(snapshot, forceRendererRebuild);
        else
            this._destroyShader();
    }

    _syncIndicator(snapshot) {
        if (!snapshot.trayEnabled) {
            this._destroyIndicator();
            return;
        }
        if (!this._indicator) {
            this._indicator = new NvdeskIndicator(this);
            Main.panel.addToStatusArea('nvdesk', this._indicator);
        }
        this._indicator.update(snapshot);
    }

    _destroyIndicator() {
        this._indicator?.destroy();
        this._indicator = null;
    }

    _ensureImage(uri) {
        if (!uri) return;
        if (!this._imageActor) {
            this._imageActor = new St.Widget({reactive: false});
            Main.layoutManager._backgroundGroup.add_child(this._imageActor);
        }
        this._imageActor.set_position(0, 0);
        this._imageActor.set_size(global.stage.width, global.stage.height);
        const escaped = uri.replaceAll('"', '%22');
        this._imageActor.set_style(`background-image: url("${escaped}"); background-size: cover;`);
    }

    _ensureShader(snapshot, forceRendererRebuild) {
        const shader = snapshot.shader;
        if (!forceRendererRebuild && this._shaderActor &&
            this._rendererGeneration === snapshot.rendererGeneration)
            return;
        this._destroyShader();
        const monitor = shader.scope === 'primary'
            ? Main.layoutManager.primaryMonitor
            : {x: 0, y: 0, width: global.stage.width, height: global.stage.height};
        this._shaderActor = new St.Bin({
            reactive: false,
            style: 'background-color: white;',
        });
        this._shaderActor.set_position(monitor.x, monitor.y);
        this._shaderActor.set_size(monitor.width, monitor.height);
        Main.layoutManager._backgroundGroup.add_child(this._shaderActor);
        const ShaderEffect = getNvdeskShaderEffectClass(shader.gnomeGlsl);
        this._shaderEffect = new ShaderEffect(shader.colorSpace);
        this._shaderActor.add_effect_with_name('nvdesk-shader', this._shaderEffect);
        this._rendererGeneration = snapshot.rendererGeneration;
        const generation = snapshot.rendererGeneration;
        const effect = this._shaderEffect;
        this._shaderFirstFrameId = effect.connect('first-frame', () => {
            if (this._rendererGeneration !== generation || this._shaderEffect !== effect)
                return;
            if (this._shaderStartupSource)
                GLib.source_remove(this._shaderStartupSource);
            this._shaderStartupSource = 0;
            if (this._shaderFirstFrameId)
                effect.disconnect(this._shaderFirstFrameId);
            this._shaderFirstFrameId = 0;
            this._report(generation, 'ready', '');
        });
        this._shaderPaintErrorId = effect.connect('paint-error', (_effect, detail) => {
            this._handleShaderPaintError(generation, `shader paint failed: ${detail}`);
        });
        const internalWidth = Math.max(1, Math.round(monitor.width * shader.resolutionPercentage / 100));
        const internalHeight = Math.max(1, Math.round(monitor.height * shader.resolutionPercentage / 100));
        const intervalMs = Math.max(1, Math.round(1000 / Math.max(1, shader.targetFps)));
        this._frame = 0;
        const updateFrame = () => {
            if (this._rendererGeneration !== generation || this._shaderEffect !== effect)
                return false;
            try {
                let mouseX = 0;
                let mouseY = 0;
                if (shader.mouseEnabled)
                    [mouseX, mouseY] = global.get_pointer();
                const scaleX = internalWidth / Math.max(1, monitor.width);
                const scaleY = internalHeight / Math.max(1, monitor.height);
                effect.update(
                    Math.max(0, Date.now() - shader.phaseStartUnixMs) / 1000,
                    this._frame++,
                    shader.mouseEnabled,
                    internalWidth,
                    internalHeight,
                    shader.mouseEnabled ? (mouseX - monitor.x) * scaleX : 0,
                    shader.mouseEnabled ? (mouseY - monitor.y) * scaleY : 0
                );
                return true;
            } catch (error) {
                // The timeout callback will remove its own source on return.
                this._frameSource = 0;
                this._failShader(generation, `shader update failed: ${error.message ?? String(error)}`);
                return false;
            }
        };
        if (!updateFrame())
            return;
        this._frameSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT, intervalMs, () => {
            return updateFrame() ? GLib.SOURCE_CONTINUE : GLib.SOURCE_REMOVE;
        });
        this._shaderStartupSource = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT,
            SHADER_STARTUP_TIMEOUT_MS,
            () => {
                this._shaderStartupSource = 0;
                this._failShader(generation, 'shader did not paint within 5 seconds');
                return GLib.SOURCE_REMOVE;
            }
        );
    }

    _report(generation, status, detail) {
        this._proxy?.ReportRendererStatusRemote(generation, status, detail, () => {});
    }

    _failShader(generation, detail) {
        if (this._rendererGeneration !== generation || !this._shaderActor)
            return;
        console.error(`Nvdesk: ${detail}`);
        this._report(generation, 'error', detail);
        this._destroyShader();
    }

    _handleShaderPaintError(generation, detail) {
        if (this._rendererGeneration !== generation || !this._shaderActor ||
            this._shaderFailureSource)
            return;
        console.error(`Nvdesk: ${detail}`);
        this._report(generation, 'error', detail);
        if (this._frameSource)
            GLib.source_remove(this._frameSource);
        this._frameSource = 0;
        if (this._shaderStartupSource)
            GLib.source_remove(this._shaderStartupSource);
        this._shaderStartupSource = 0;
        this._shaderFailureSource = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
            this._shaderFailureSource = 0;
            if (this._rendererGeneration === generation)
                this._destroyShader();
            return GLib.SOURCE_REMOVE;
        });
    }

    _destroyShader() {
        if (this._frameSource) GLib.source_remove(this._frameSource);
        if (this._shaderStartupSource) GLib.source_remove(this._shaderStartupSource);
        if (this._shaderFailureSource) GLib.source_remove(this._shaderFailureSource);
        this._frameSource = 0;
        this._shaderStartupSource = 0;
        this._shaderFailureSource = 0;
        if (this._shaderEffect && this._shaderFirstFrameId)
            this._shaderEffect.disconnect(this._shaderFirstFrameId);
        if (this._shaderEffect && this._shaderPaintErrorId)
            this._shaderEffect.disconnect(this._shaderPaintErrorId);
        this._shaderFirstFrameId = 0;
        this._shaderPaintErrorId = 0;
        this._shaderActor?.destroy();
        this._shaderActor = null;
        this._shaderEffect = null;
        this._rendererGeneration = 0;
    }

    _clearActors() {
        this._destroyShader();
        this._imageActor?.destroy();
        this._imageActor = null;
    }
}
