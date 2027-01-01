// linux-desktop-mcp: window control for GNOME Shell.
//
// Exported on the Shell's own bus connection, so the server calls `org.gnome.Shell` and no other
// program can pose as this extension. Not active on the lock screen ("user" session mode only).

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Pango from 'gi://Pango';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const API_VERSION = 4;
const OBJECT_PATH = '/io/github/linux_desktop_mcp/Shell';
const IFACE = `
<node>
  <interface name="io.github.linux_desktop_mcp.Shell">
    <method name="GetVersion"><arg type="u" direction="out"/></method>
    <method name="ListWindows"><arg type="s" direction="out"/></method>
    <method name="FocusWindow"><arg type="s" direction="in"/></method>
    <method name="MoveWindow"><arg type="s" direction="in"/><arg type="s" direction="in"/></method>
    <method name="SetWindowGeometry">
      <arg type="s" direction="in"/><arg type="b" direction="in"/><arg type="i" direction="in"/><arg type="i" direction="in"/>
      <arg type="b" direction="in"/><arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="s" direction="out"/>
    </method>
    <method name="GetWorkspaces"><arg type="as" direction="out"/></method>
    <method name="GetPointer"><arg type="i" direction="out"/><arg type="i" direction="out"/></method>
    <method name="GetKeybindings"><arg type="a(sas)" direction="out"/></method>
    <method name="SetIndicator"><arg type="s" direction="in"/></method>
    <signal name="IndicatorAction"><arg type="s"/></signal>
    <signal name="WindowEvent"><arg type="s"/><arg type="s"/></signal>
  </interface>
</node>`;

const ERROR = 'io.github.linux_desktop_mcp.Error';
const FOCUS_POLL_MS = 20;
const FOCUS_TIMEOUT_MS = 1500;

// Longer than the server waits for a new size.
const WAKE_MS = 2000;

const BORDER_PX = 5;
const FADE_MS = 110;
// GNOME itself uses <Super><Shift>Escape.
const STOP_KEY = '<Super><Shift>BackSpace';
const CARD_WIDTH = 420;
const CARD_MARGIN = 12;
// The card can open right under the pointer: a click already on its way must not answer it.
const CARD_ARM_MS = 500;
// Normal and hovered.
const CARD_COLORS = {
    allow: ['#16A34A', '#22C55E'],
    handover: ['#EA580C', '#F97316'],
    deny: ['#3F3F46', '#DC2626'],
};
const BUTTON_LABELS = {stop: 'Stop', resume: 'Resume', takeback: 'Take back'};

const WINDOW_TYPES = [
    Meta.WindowType.NORMAL,
    Meta.WindowType.DIALOG,
    Meta.WindowType.MODAL_DIALOG,
    Meta.WindowType.UTILITY,
];

const KEYBINDING_SCHEMAS = [
    'org.gnome.desktop.wm.keybindings',
    'org.gnome.shell.keybindings',
    'org.gnome.mutter.keybindings',
    'org.gnome.mutter.wayland.keybindings',
    'org.gnome.settings-daemon.plugins.media-keys',
];
const MEDIA_KEYS = 'org.gnome.settings-daemon.plugins.media-keys';

function isAppWindow(w) {
    return w && !w.is_override_redirect() && WINDOW_TYPES.includes(w.get_window_type());
}

function appWindows() {
    return global.get_window_actors().map(a => a.meta_window).filter(isAppWindow);
}

function workspaceName(w) {
    if (w.is_on_all_workspaces())
        return 'all';
    const ws = w.get_workspace();
    return ws ? String(ws.index() + 1) : 'all';
}

function describe(w) {
    // Content area: no shadow, and no titlebar on X11 windows that Mutter decorates. AT-SPI
    // positions are relative to it.
    const r = w.frame_rect_to_client_rect(w.get_frame_rect());
    return {
        id: String(w.get_id()),
        pid: w.get_pid(),
        class: w.get_wm_class() || w.get_gtk_application_id() || '',
        title: w.get_title() || '',
        workspace: workspaceName(w),
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    };
}

function box(orientation, spacing, params = {}) {
    // Not St.BoxLayout: how it is told to be vertical depends on the GNOME version.
    const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
    return new St.Widget({layout_manager: new Clutter.BoxLayout({orientation, spacing: spacing * scale}), ...params});
}

function text(content, style) {
    const label = new St.Label({text: String(content ?? ''), style, x_expand: true});
    label.clutter_text.line_wrap = true;
    label.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
    label.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
    return label;
}

// The agent's request to use the screen, with Allow and Deny, in the top right corner of every
// monitor. It takes no keyboard focus, so nothing the user is typing can answer it.
class RequestCard {
    constructor(spec, onAnswer) {
        this._spec = spec;
        this._onAnswer = onAnswer;
        this._cards = [];
        this._buttons = [];
        this._countdowns = [];
        this._armed = false;
        this._build(true);
        this._armSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT, CARD_ARM_MS, () => {
            this._armSource = 0;
            this._armed = true;
            this._buttons.forEach(b => (b.reactive = true));
            return GLib.SOURCE_REMOVE;
        });
        this._tickSource = !spec.deadline_ms ? 0 : GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
            this._tick();
            return GLib.SOURCE_CONTINUE;
        });
        Main.layoutManager.connectObject('monitors-changed', () => this._rebuild(), this);
        global.display.connectObject('workareas-changed', () => this._rebuild(), this);
    }

    destroy() {
        Main.layoutManager.disconnectObject(this);
        global.display.disconnectObject(this);
        for (const source of [this._armSource, this._tickSource]) {
            if (source)
                GLib.source_remove(source);
        }
        this._clear();
    }

    _clear() {
        for (const card of this._cards) {
            card.remove_all_transitions();
            Main.layoutManager.removeChrome(card);
            card.destroy();
        }
        this._cards = [];
        this._buttons = [];
        this._countdowns = [];
    }

    _rebuild() {
        this._clear();
        this._build(false);
    }

    _build(fresh) {
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
        for (const m of Main.layoutManager.monitors) {
            const area = Main.layoutManager.getWorkAreaForMonitor(m.index);
            const width = Math.min(CARD_WIDTH * scale, area.width);
            const card = this._card(width, scale);
            card.set_position(area.x + Math.max(0, area.width - width - CARD_MARGIN * scale),
                area.y + CARD_MARGIN * scale);
            Main.layoutManager.addTopChrome(card);
            this._cards.push(card);
            if (fresh) {
                card.opacity = 0;
                card.ease({opacity: 255, duration: FADE_MS, mode: Clutter.AnimationMode.EASE_OUT_CUBIC});
            }
        }
        this._tick();
    }

    _card(width, scale) {
        const {title, window, reason, steps, estimate, deadline_ms: deadline, buttons} = this._spec;
        const card = box(Clutter.Orientation.VERTICAL, 10, {width, reactive: true,
            style: 'background-color: #18181B; border: 2px solid #F59E0B; border-radius: 12px; padding: 14px;'});
        card.add_child(text(title, 'color: #FEF3C7; font-weight: bold;'));
        card.add_child(text(window, 'color: #A1A1AA; font-size: 0.9em;'));
        card.add_child(text(reason, 'color: #FAFAFA;'));
        if (steps?.length) {
            const list = box(Clutter.Orientation.VERTICAL, 3, {x_expand: true,
                style: 'background-color: #27272A; border-radius: 6px; padding: 6px 8px;'});
            for (const step of steps)
                list.add_child(text(step, 'color: #E4E4E7; font-size: 0.9em;'));
            card.add_child(list);
        }
        if (estimate)
            card.add_child(text(estimate, 'color: #FDBA74; font-size: 0.9em;'));
        if (deadline) {
            const label = text('', 'color: #FBBF24; font-size: 0.9em;');
            const track = new St.Widget({x_expand: true, height: 8 * scale,
                style: 'background-color: #3F3F46; border-radius: 4px;'});
            const bar = new St.Widget({height: 8 * scale,
                style: 'background-color: #F59E0B; border-radius: 4px;'});
            track.add_child(bar);
            card.add_child(label);
            card.add_child(track);
            // Padding and border on both sides.
            this._countdowns.push({label, bar, width: width - 32 * scale});
        }
        const row = box(Clutter.Orientation.HORIZONTAL, 8, {x_expand: true});
        for (const [action, label] of buttons) {
            // The button that says yes is green; "Let it finish" is orange beside it.
            const yes = action !== 'deny' && action === buttons[0][0];
            const [normal, hovered] = CARD_COLORS[yes ? 'allow' : action] ?? CARD_COLORS.deny;
            const b = new St.Button({label, x_expand: true, can_focus: true, track_hover: true,
                reactive: this._armed});
            const paint = () => (b.style = `background-color: ${b.hover ? hovered : normal}; color: white; border-radius: 8px; padding: 8px; font-weight: bold;`);
            paint();
            b.connect('notify::hover', paint);
            b.connect('clicked', () => this._onAnswer(action));
            this._buttons.push(b);
            row.add_child(b);
        }
        card.add_child(row);
        return card;
    }

    _tick() {
        const {created_ms: created, deadline_ms: deadline} = this._spec;
        const left = Math.max(0, deadline - Date.now());
        for (const {label, bar, width} of this._countdowns) {
            label.text = `Time-bound request: auto-deny in ${Math.ceil(left / 1000)} s`;
            bar.width = Math.round(width * Math.min(1, left / Math.max(1, deadline - created)));
        }
    }
}

// What the agent is doing: a click-through border around every monitor, and a label with buttons in
// the top bar, where it covers no window. The overlay process decides what to show.
class Indicator {
    constructor(onAction) {
        this._onAction = onAction;
        this._edges = [];
        this._border = null;
        this._pulse = false;
        this._badgeKey = '';
        this._card = null;
        this._cardKey = '';
        this._answered = null;
        this._accel = global.display.grab_accelerator(STOP_KEY, Meta.KeyBindingFlags.IGNORE_AUTOREPEAT);
        if (this._accel !== Meta.KeyBindingAction.NONE) {
            this._accelName = Meta.external_binding_name_for_action(this._accel);
            Main.wm.allowKeybinding(this._accelName, Shell.ActionMode.ALL);
        }
        global.display.connectObject('accelerator-activated', (_d, action) => {
            if (action === this._accel)
                this._onAction('stop');
        }, this);
        Main.layoutManager.connectObject('monitors-changed', () => {
            const [color, pulse] = [this._border, this._pulse];
            this._clearBorder();
            this._setBorder(color, pulse);
        }, this);
    }

    destroy() {
        global.display.disconnectObject(this);
        Main.layoutManager.disconnectObject(this);
        if (this._accel !== Meta.KeyBindingAction.NONE) {
            Main.wm.allowKeybinding(this._accelName, Shell.ActionMode.NONE);
            global.display.ungrab_accelerator(this._accel);
        }
        this._clearBorder();
        this._card?.destroy();
        this._card = null;
        this._button?.destroy();
        this._button = null;
    }

    update({border, pulse, badge, buttons, card}) {
        this._setBorder(/^#[0-9a-f]{6}$/i.test(border ?? '') ? border : null, Boolean(pulse));
        this._setBadge(badge, (buttons ?? []).filter(b => b in BUTTON_LABELS));
        this._setCard(card ?? null);
    }

    _setCard(spec) {
        // An answered request can still be sent until the server has the answer.
        if (spec?.id !== this._answered)
            this._answered = null;
        else
            spec = null;
        const key = spec ? JSON.stringify(spec) : '';
        if (key === this._cardKey)
            return;
        this._card?.destroy();
        this._card = null;
        this._cardKey = key;
        if (!spec)
            return;
        this._card = new RequestCard(spec, action => {
            this._answered = spec.id;
            this._setCard(spec);
            this._onAction(`${action} ${spec.id}`);
        });
    }

    _clearBorder() {
        for (const edge of this._edges) {
            edge.remove_all_transitions();
            Main.layoutManager.removeChrome(edge);
            edge.destroy();
        }
        this._edges = [];
        this._border = null;
        this._pulse = false;
    }

    _setBorder(color, pulse) {
        if (color === this._border && pulse === this._pulse)
            return;
        if (!color) {
            this._clearBorder();
            return;
        }
        const fresh = this._edges.length === 0;
        if (fresh) {
            const size = BORDER_PX * St.ThemeContext.get_for_stage(global.stage).scale_factor;
            for (const m of Main.layoutManager.monitors) {
                for (const [x, y, width, height] of [
                    [m.x, m.y, m.width, size],
                    [m.x, m.y + m.height - size, m.width, size],
                    [m.x, m.y + size, size, m.height - 2 * size],
                    [m.x + m.width - size, m.y + size, size, m.height - 2 * size],
                ]) {
                    const edge = new St.Widget({x, y, width, height, reactive: false});
                    // Also above fullscreen windows; clicks go through.
                    Main.layoutManager.addTopChrome(edge);
                    this._edges.push(edge);
                }
            }
        }
        for (const edge of this._edges) {
            edge.style = `background-color: ${color};`;
            edge.remove_all_transitions();
            if (pulse && St.Settings.get().enable_animations) {
                edge.opacity = 255;
                edge.ease({opacity: 90, duration: 700, autoReverse: true, repeatCount: -1,
                    mode: Clutter.AnimationMode.EASE_IN_OUT_SINE});
            } else if (fresh) {
                edge.opacity = 0;
                edge.ease({opacity: 255, duration: FADE_MS, mode: Clutter.AnimationMode.EASE_OUT_CUBIC});
            } else {
                edge.opacity = 255;
            }
        }
        this._border = color;
        this._pulse = pulse;
    }

    _setBadge(badge, buttons) {
        // Keep the buttons while only the text changes, so a click in progress isn't lost.
        const color = /^#[0-9a-f]{6}$/i.test(badge?.color ?? '') ? badge.color : '#1D4ED8';
        const key = badge ? JSON.stringify([color, buttons]) : '';
        if (key !== this._badgeKey) {
            this._button?.destroy();
            this._button = null;
            this._badgeKey = key;
        }
        if (!badge)
            return;
        if (!this._button) {
            this._button = new PanelMenu.Button(0, 'linux-desktop-mcp', true);
            const box = new St.BoxLayout({y_align: Clutter.ActorAlign.CENTER,
                style: `background-color: ${color}; color: white; border-radius: 12px; padding: 1px 4px 1px 10px;`});
            this._label = new St.Label({y_align: Clutter.ActorAlign.CENTER,
                style: 'max-width: 420px; padding-right: 6px; font-weight: bold;'});
            this._label.clutter_text.ellipsize = Pango.EllipsizeMode.END;
            box.add_child(this._label);
            for (const action of buttons) {
                const b = new St.Button({label: BUTTON_LABELS[action], can_focus: true, track_hover: true,
                    y_align: Clutter.ActorAlign.CENTER,
                    style: `background-color: white; color: ${color}; border-radius: 9px; padding: 0 10px; margin: 0 2px; font-weight: bold;`});
                b.connect('clicked', () => this._onAction(action));
                box.add_child(b);
            }
            this._button.add_child(box);
            Main.panel.addToStatusArea('linux-desktop-mcp', this._button, 1, 'left');
        }
        const text = String(badge.text ?? '');
        if (this._label.text !== text)
            this._label.text = text;
    }
}

export default class LinuxDesktopMcpExtension extends Extension {
    enable() {
        this._opening = new Map();
        this._windows = new Map();
        this._waiting = new Map();
        this._awake = new Map();
        this._indicator = null;
        this._indicatorOwner = null;
        this._indicatorWatch = 0;

        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, OBJECT_PATH);

        for (const w of appWindows())
            this._track(w);
        global.display.connectObject(
            'window-created', (_d, w) => this._onCreated(w),
            'notify::focus-window', () => {
                const w = global.display.focus_window;
                if (isAppWindow(w))
                    this._emit('focused', describe(w));
            }, this);
    }

    disable() {
        global.display.disconnectObject(this);
        for (const [w, ids] of this._opening)
            ids.forEach(id => w.disconnect(id));
        for (const [w, id] of this._windows)
            w.disconnect(id);
        for (const [source, invocation] of this._waiting) {
            GLib.source_remove(source);
            invocation.return_dbus_error(ERROR, 'The extension was turned off');
        }
        for (const [source, clone] of this._awake) {
            GLib.source_remove(source);
            clone.destroy();
        }
        this._awake = null;
        this._opening = null;
        this._windows = null;
        this._waiting = null;
        this._dropIndicator();
        this._dbus.unexport();
        this._dbus = null;
    }

    // --- events ---------------------------------------------------------------------------------

    _emit(kind, info) {
        this._dbus?.emit_signal('WindowEvent',
            new GLib.Variant('(ss)', [kind, JSON.stringify(info)]));
    }

    _onCreated(w) {
        // A Wayland window has its class, title and size only after its first commit. Waiting for
        // it to be painted would miss windows on hidden workspaces.
        const ready = () => {
            const r = w.get_frame_rect();
            if (!isAppWindow(w) || r.width <= 0 || r.height <= 0)
                return false;
            drop();
            this._track(w);
            this._emit('opened', describe(w));
            return true;
        };
        const ids = [];
        const drop = () => {
            ids.forEach(id => w.disconnect(id));
            this._opening.delete(w);
        };
        if (ready())
            return;
        ids.push(w.connect('size-changed', ready), w.connect('unmanaging', drop));
        this._opening.set(w, ids);
    }

    _track(w) {
        const id = w.connect('unmanaging', () => {
            const info = describe(w);
            w.disconnect(id);
            this._windows.delete(w);
            this._emit('closed', info);
        });
        this._windows.set(w, id);
    }

    // --- methods --------------------------------------------------------------------------------

    _find(id) {
        const w = appWindows().find(x => String(x.get_id()) === id);
        if (!w)
            throw new Error(`Window not found: ${id}`);
        return w;
    }

    GetVersion() {
        return API_VERSION;
    }

    ListWindows() {
        // While the overview, a Shell menu or a system dialog is open, keys and clicks go there.
        const usable = Main.actionMode === Shell.ActionMode.NORMAL;
        const focus = global.display.focus_window;
        return JSON.stringify(appWindows().map(w =>
            ({...describe(w), focused: usable && w === focus})));
    }

    FocusWindowAsync([id], invocation) {
        // Reply once the window really has the focus. The overview has to be gone before: its
        // `hidden` signal comes before it releases its grab, which gives the focus to the last
        // used window.
        let activated = false;
        let waited = 0;
        const step = () => {
            const ready = Main.actionMode === Shell.ActionMode.NORMAL;
            const late = waited >= FOCUS_TIMEOUT_MS;
            try {
                const w = this._find(id);
                if (!activated && (ready || late)) {
                    Main.activateWindow(w);
                    activated = true;
                }
                if (!late && !(activated && global.display.focus_window === w))
                    return GLib.SOURCE_CONTINUE;
                invocation.return_value(null);
            } catch (e) {
                invocation.return_dbus_error(ERROR, e.message);
            }
            return GLib.SOURCE_REMOVE;
        };
        Main.overview.hide();
        if (step() === GLib.SOURCE_REMOVE)
            return;
        const source = GLib.timeout_add(GLib.PRIORITY_DEFAULT, FOCUS_POLL_MS, () => {
            waited += FOCUS_POLL_MS;
            const next = step();
            if (next === GLib.SOURCE_REMOVE)
                this._waiting.delete(source);
            return next;
        });
        this._waiting.set(source, invocation);
    }

    MoveWindowAsync([id, workspace], invocation) {
        try {
            const w = this._find(id);
            const index = /^[1-9][0-9]*$/.test(workspace) ? Number(workspace) - 1 : -1;
            if (index < 0 || index >= global.workspace_manager.get_n_workspaces())
                throw new Error(`Workspace not found: ${workspace}`);
            w.change_workspace_by_index(index, false);
            invocation.return_value(null);
        } catch (e) {
            invocation.return_dbus_error(ERROR, e.message);
        }
    }

    // Rectangles are of the content area, as ListWindows reports them. Replies with what may keep
    // the window from taking them. Neither focus nor stacking changes.
    SetWindowGeometryAsync([id, move, x, y, resize, width, height], invocation) {
        try {
            const w = this._find(id);
            if (w.is_fullscreen())
                throw new Error('The window is fullscreen: it was not changed');
            const frame = w.get_frame_rect();
            const r = w.frame_rect_to_client_rect(frame);
            const left = move ? x - (r.x - frame.x) : frame.x;
            const top = move ? y - (r.y - frame.y) : frame.y;
            const [h, v] = [w.maximized_horizontally, w.maximized_vertically];
            const state = h && v ? 'maximized' : h || v ? 'tiled' : '';
            this._wake(w);
            if (resize)
                w.move_resize_frame(true, left, top, width + frame.width - r.width, height + frame.height - r.height);
            else
                w.move_frame(true, left, top);
            invocation.return_value(new GLib.Variant('(s)', [state]));
        } catch (e) {
            invocation.return_dbus_error(ERROR, e.message);
        }
    }

    // A window nobody sees gets no frame callbacks, and an app waiting for one takes a new size
    // late or never. A one-pixel, all but transparent copy of it counts as seen.
    _wake(w) {
        const actor = w.get_compositor_private();
        if (!actor)
            return;
        const clone = new Clutter.Clone({source: actor, width: 1, height: 1, opacity: 1});
        Main.uiGroup.add_child(clone);
        const source = GLib.timeout_add(GLib.PRIORITY_DEFAULT, WAKE_MS, () => {
            this._awake.delete(source);
            clone.destroy();
            return GLib.SOURCE_REMOVE;
        });
        this._awake.set(source, clone);
    }

    // The first caller owns the indicator until it leaves the bus, so no other program can hide it.
    SetIndicatorAsync([json], invocation) {
        try {
            const sender = invocation.get_sender();
            if (this._indicatorOwner && this._indicatorOwner !== sender)
                throw new Error('Another process shows the indicator');
            const spec = JSON.parse(json);
            if (!this._indicatorOwner) {
                this._indicatorOwner = sender;
                this._indicatorWatch = Gio.bus_watch_name_on_connection(Gio.DBus.session, sender,
                    Gio.BusNameWatcherFlags.NONE, null, () => this._dropIndicator());
                this._indicator = new Indicator(action => this._dbus?.emit_signal(
                    'IndicatorAction', new GLib.Variant('(s)', [action])));
            }
            this._indicator.update(spec);
            invocation.return_value(null);
        } catch (e) {
            invocation.return_dbus_error(ERROR, e.message);
        }
    }

    _dropIndicator() {
        if (this._indicatorWatch)
            Gio.bus_unwatch_name(this._indicatorWatch);
        this._indicatorWatch = 0;
        this._indicatorOwner = null;
        this._indicator?.destroy();
        this._indicator = null;
    }

    GetWorkspaces() {
        return [String(global.workspace_manager.get_active_workspace_index() + 1)];
    }

    GetPointer() {
        const [x, y] = global.get_pointer();
        return [Math.round(x), Math.round(y)];
    }

    GetKeybindings() {
        const out = [];
        const source = Gio.SettingsSchemaSource.get_default();
        for (const name of KEYBINDING_SCHEMAS) {
            const schema = source.lookup(name, true);
            if (!schema)
                continue;
            const settings = new Gio.Settings({settings_schema: schema});
            for (const key of schema.list_keys()) {
                const value = settings.get_value(key);
                if (value.get_type_string() === 'as' && key !== 'custom-keybindings')
                    out.push([key, value.deepUnpack()]);
            }
            if (name === MEDIA_KEYS) {
                const custom = source.lookup(`${MEDIA_KEYS}.custom-keybinding`, true);
                for (const path of custom ? settings.get_strv('custom-keybindings') : []) {
                    const s = new Gio.Settings({settings_schema: custom, path});
                    out.push([s.get_string('name') || path, [s.get_string('binding')]]);
                }
            }
        }
        return out;
    }
}
