//! One video pane: picture (with digital zoom), hover title bar, status, sound toggle, and (for
//! live PTZ cameras) a control popover.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use lapi::{PtzAction, Stream};

use crate::{
    app::{self, App, Cam, spawn_bg},
    sites::now,
    ui::zoom::ZoomView,
    video::{Event, Player},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Live,
    Playback,
}

/// Longest stretch one replay session asks the NVR for; it continues with a new one at the end.
const REPLAY_WINDOW: i64 = 6 * 3600;
/// A live stream that delivers no new frame for this long is restarted.
const FROZEN_AFTER: Duration = Duration::from_secs(10);
/// The same, before its first frame: connecting and waiting for a keyframe take a while.
const NO_FIRST_FRAME_AFTER: Duration = Duration::from_secs(30);
/// Wait before the first automatic live restart; it doubles on every failure in a row.
const RETRY_BASE_SECS: u32 = 5;
const RETRY_MAX_SECS: u32 = 120;

fn reduce_quality(attempt: u32, main: bool, layout: usize, enlarged: bool, reduced: bool) -> bool {
    // A failed substream must not strand a camera that only serves the main stream.
    attempt >= 1 && main && layout >= 9 && !enlarged && !reduced
}

fn retry_delay(attempt: u32) -> u32 {
    (RETRY_BASE_SECS << attempt.min(8)).min(RETRY_MAX_SECS)
}

pub type Callback = Box<dyn Fn()>;
pub type CamCallback = Box<dyn Fn(Cam)>;

/// Drag payload for a camera: `site<US>channel`.
pub const CAM_SEP: char = '\u{1f}';

pub fn cam_to_drag(cam: &Cam) -> String {
    format!("{}{CAM_SEP}{}", cam.site, cam.channel)
}

pub fn cam_from_drag(s: &str) -> Option<Cam> {
    let (site, ch) = s.split_once(CAM_SEP)?;
    Some(Cam {
        site: site.to_string(),
        channel: ch.parse().ok()?,
    })
}

pub struct Tile {
    pub root: gtk::Overlay,
    picture: gtk::Picture,
    zoom: ZoomView,
    /// Zoom factor while magnified; clicking it resets.
    zoom_badge: gtk::Button,
    zoom_reset: gio::SimpleAction,
    /// Pointer position over the tile, for zooming around it.
    pointer: Cell<(f64, f64)>,
    caption: gtk::Box,
    name: gtk::Label,
    site: gtk::Label,
    info: gtk::Label,
    live_badge: gtk::Label,
    status_box: gtk::Box,
    spinner: adw::Spinner,
    status: gtk::Label,
    retry: gtk::Button,
    placeholder: gtk::Box,
    bar: gtk::Revealer,
    sd: gtk::ToggleButton,
    hd: gtk::ToggleButton,
    ptz: gtk::MenuButton,
    snapshot: gtk::Button,
    restore: gtk::Button,
    /// Sound on/off; shown only when the stream has an audio track.
    audio: gtk::ToggleButton,
    pub close: gtk::Button,
    app: Rc<App>,
    mode: Mode,
    pub cam: RefCell<Option<Cam>>,
    player: RefCell<Option<Player>>,
    /// The local RTSP proxy feeding the player, for cloud sites.
    media: RefCell<Option<crate::sites::Media>>,
    /// Replay: wall-clock second at media position 0.
    replay_start: Cell<Option<i64>>,
    /// Replay: the end the current session asked for (window end or "now").
    replay_end: Cell<Option<i64>>,
    last_replay: Cell<Option<i64>>,
    /// Replay speed and pause state wanted by the view, applied once each stream is up.
    wanted_rate: Cell<f64>,
    paused: Cell<bool>,
    /// Bumped on every (re)start so late async results for an old request are dropped.
    request: Cell<u64>,
    /// Bumped when a keep-picture restart begins, so an older upgrade cannot replace the picture.
    upgrade: Cell<u64>,
    /// Live restarts since the last sustained stretch of video.
    restarts: Cell<u32>,
    software: Cell<bool>,
    reduced: Cell<bool>,
    suspended: Cell<bool>,
    pending: RefCell<Option<tokio_util::sync::CancellationToken>>,
    /// When the current stream was asked for, and how long the last one took to start.
    started_at: Cell<Option<Instant>>,
    startup: Cell<f64>,
    /// The stream of the current request has reached PLAYING.
    ready: Cell<bool>,
    /// The camera the PTZ popover was built for.
    ptz_for: RefCell<Option<Cam>>,
    hovered: Cell<bool>,
    pub ended: Cell<bool>,
    pub on_ended: RefCell<Option<Callback>>,
    /// The stream reached PLAYING (playback only).
    pub on_playing: RefCell<Option<Callback>>,
    pub on_stream_toggled: RefCell<Option<Callback>>,
    /// A camera was dropped on this tile.
    pub on_drop: RefCell<Option<CamCallback>>,
    /// "Enlarge" from the context menu.
    pub on_enlarge: RefCell<Option<Callback>>,
    /// Sound was turned on for this tile.
    pub on_audio: RefCell<Option<Callback>>,
}

impl Tile {
    pub fn new(app: &Rc<App>, mode: Mode, placeholder_text: &str) -> Rc<Self> {
        let zoom = ZoomView::default();
        let picture = zoom.picture().clone();
        let frame = gtk::Box::builder().css_classes(["tile"]).build();
        frame.append(&zoom);

        // Camera name, bottom left; controls along the top on hover; badges bottom right.
        let name = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["tile-name"])
            .build();
        let site = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["tile-site"])
            .build();
        let titles = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::End)
            .css_classes(["tile-caption"])
            .visible(false)
            .build();
        titles.append(&name);
        titles.append(&site);
        let info = gtk::Label::builder()
            .css_classes(["tile-badge"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let sd = gtk::ToggleButton::builder()
            .label("SD")
            .active(true)
            .tooltip_text("Sub stream: light on bandwidth")
            .build();
        let hd = gtk::ToggleButton::builder()
            .label("HD")
            .group(&sd)
            .tooltip_text("Main stream: full resolution")
            .build();
        let quality = gtk::Box::builder()
            .css_classes(["linked", "tile-quality"])
            .valign(gtk::Align::Center)
            .build();
        quality.append(&sd);
        quality.append(&hd);
        let snapshot = gtk::Button::builder()
            .icon_name("camera-photo-symbolic")
            .tooltip_text("Save snapshot")
            .css_classes(["flat", "tile-btn"])
            .valign(gtk::Align::Center)
            .build();
        let audio = gtk::ToggleButton::builder()
            .icon_name("audio-volume-muted-symbolic")
            .tooltip_text("Sound")
            .css_classes(["flat", "tile-btn"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let ptz = gtk::MenuButton::builder()
            .icon_name("find-location-symbolic")
            .tooltip_text("PTZ controls")
            .css_classes(["flat", "tile-btn"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let restore = gtk::Button::builder()
            .icon_name("view-restore-symbolic")
            .tooltip_text("Back to grid (Esc)")
            .css_classes(["flat", "tile-btn"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let close = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Remove camera")
            .css_classes(["flat", "tile-btn"])
            .valign(gtk::Align::Center)
            .build();
        let bar_box = gtk::Box::builder()
            .spacing(6)
            .css_classes(["tile-bar"])
            .build();
        bar_box.append(&gtk::Box::builder().hexpand(true).build());
        for w in [
            info.upcast_ref::<gtk::Widget>(),
            quality.upcast_ref(),
            audio.upcast_ref(),
            snapshot.upcast_ref(),
            ptz.upcast_ref(),
            restore.upcast_ref(),
            close.upcast_ref(),
        ] {
            bar_box.append(w);
        }
        let bar = gtk::Revealer::builder()
            .child(&bar_box)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .valign(gtk::Align::Start)
            .build();

        let live_badge = gtk::Label::builder()
            .label("● LIVE")
            .css_classes(["live-badge"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let zoom_badge = gtk::Button::builder()
            .css_classes(["zoom-badge"])
            .tooltip_text("Reset zoom")
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let badges = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_end(8)
            .margin_bottom(8)
            .build();
        badges.append(&zoom_badge);
        badges.append(&live_badge);

        // Centre status: spinner / message / retry.
        let spinner = adw::Spinner::builder()
            .width_request(28)
            .height_request(28)
            .build();
        let status = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .max_width_chars(40)
            .build();
        let retry = gtk::Button::builder()
            .label("Retry")
            .css_classes(["pill", "small-pill"])
            .halign(gtk::Align::Center)
            .visible(false)
            .build();
        let status_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["tile-status"])
            .visible(false)
            .build();
        status_box.append(&spinner);
        status_box.append(&status);
        status_box.append(&retry);

        let placeholder = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["tile-empty"])
            .build();
        let icon = gtk::Image::builder()
            .icon_name("camera-video-symbolic")
            .pixel_size(40)
            .build();
        placeholder.append(&icon);
        placeholder.append(
            &gtk::Label::builder()
                .label(placeholder_text)
                .wrap(true)
                .justify(gtk::Justification::Center)
                .build(),
        );

        let root = gtk::Overlay::builder()
            .child(&frame)
            .hexpand(true)
            .vexpand(true)
            .focusable(true)
            .css_classes(["tile-root"])
            .build();
        root.add_overlay(&placeholder);
        root.add_overlay(&status_box);
        root.add_overlay(&titles);
        root.add_overlay(&badges);
        root.add_overlay(&bar);

        let tile = Rc::new(Self {
            root,
            picture,
            zoom,
            zoom_badge,
            zoom_reset: gio::SimpleAction::new("zoom-reset", None),
            pointer: Cell::default(),
            caption: titles,
            name,
            site,
            info,
            live_badge,
            status_box,
            spinner,
            status,
            retry,
            placeholder,
            bar,
            sd,
            hd,
            ptz,
            snapshot,
            restore,
            audio,
            close,
            app: app.clone(),
            mode,
            cam: RefCell::default(),
            player: RefCell::default(),
            media: RefCell::default(),
            replay_start: Cell::default(),
            replay_end: Cell::default(),
            last_replay: Cell::default(),
            wanted_rate: Cell::new(1.0),
            paused: Cell::default(),
            request: Cell::default(),
            upgrade: Cell::default(),
            restarts: Cell::default(),
            software: Cell::default(),
            reduced: Cell::default(),
            suspended: Cell::default(),
            pending: RefCell::default(),
            started_at: Cell::default(),
            startup: Cell::default(),
            ready: Cell::default(),
            ptz_for: RefCell::default(),
            hovered: Cell::default(),
            ended: Cell::default(),
            on_ended: RefCell::default(),
            on_playing: RefCell::default(),
            on_stream_toggled: RefCell::default(),
            on_drop: RefCell::default(),
            on_enlarge: RefCell::default(),
            on_audio: RefCell::default(),
        });
        tile.wire();
        tile
    }

    fn wire(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.hd.connect_toggled(move |_| {
            let Some(t) = weak.upgrade() else { return };
            if t.cam.borrow().is_none() {
                return;
            }
            if t.mode == Mode::Live {
                t.reset_quality();
                t.restarts.set(0);
                t.play_live();
            }
            if let Some(f) = t.on_stream_toggled.borrow().as_ref() {
                f();
            }
        });

        let weak = Rc::downgrade(self);
        self.retry.connect_clicked(move |_| {
            if let Some(t) = weak.upgrade() {
                t.reload();
            }
        });

        let weak = Rc::downgrade(self);
        self.ptz.connect_active_notify(move |_| {
            if let Some(t) = weak.upgrade() {
                t.update_bar();
            }
        });

        let weak = Rc::downgrade(self);
        self.restore.connect_clicked(move |_| {
            let Some(t) = weak.upgrade() else { return };
            if let Some(f) = t.on_enlarge.borrow().as_ref() {
                f();
            }
        });

        let weak = Rc::downgrade(self);
        self.snapshot.connect_clicked(move |_| {
            if let Some(t) = weak.upgrade() {
                t.save_snapshot();
            }
        });

        let weak = Rc::downgrade(self);
        self.audio.connect_toggled(move |b| {
            let Some(t) = weak.upgrade() else { return };
            let on = b.is_active();
            b.set_icon_name(if on {
                "audio-volume-high-symbolic"
            } else {
                "audio-volume-muted-symbolic"
            });
            b.set_tooltip_text(Some(if on { "Mute" } else { "Sound" }));
            let r = t.player.borrow().as_ref().map(|p| p.set_audio(on));
            match r {
                Some(Err(e)) => {
                    t.app.toast(format!("No sound: {e:#}"));
                    b.set_active(false);
                }
                _ if on => {
                    if let Some(f) = t.on_audio.borrow().as_ref() {
                        f();
                    }
                }
                _ => {}
            }
        });

        self.wire_zoom();

        // Title bar shows on hover; selection is shown by the border.
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(t) = weak.upgrade() {
                t.pointer.set((x, y));
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |_, _, _| {
            if let Some(t) = weak.upgrade() {
                t.hovered.set(true);
                t.update_bar();
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(t) = weak.upgrade() {
                t.hovered.set(false);
                t.update_bar();
            }
        });
        self.root.add_controller(motion);

        // Drag a camera from one Live tile to another (when not zoomed: then dragging pans).
        if self.mode == Mode::Live {
            let drag = gtk::DragSource::builder()
                .actions(gdk::DragAction::COPY)
                .build();
            let weak = Rc::downgrade(self);
            drag.connect_prepare(move |_, _, _| {
                let t = weak.upgrade()?;
                if t.zoom.zoom() > 1.0 {
                    return None;
                }
                let cam = t.cam.borrow().clone()?;
                Some(gdk::ContentProvider::for_value(
                    &cam_to_drag(&cam).to_value(),
                ))
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_begin(move |src, _| {
                if let Some(t) = weak.upgrade() {
                    src.set_icon(Some(&gtk::WidgetPaintable::new(Some(&t.caption))), 0, 0);
                }
            });
            self.root.add_controller(drag);
        }

        // Drop a camera from the sidebar or another tile onto this tile.
        let drop = gtk::DropTarget::new(glib::types::Type::STRING, gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let Some(t) = weak.upgrade() else {
                return false;
            };
            let Some(cam) = value.get::<String>().ok().and_then(|s| cam_from_drag(&s)) else {
                return false;
            };
            if let Some(f) = t.on_drop.borrow().as_ref() {
                f(cam);
                return true;
            }
            false
        });
        self.root.add_controller(drop);

        // Right-click menu.
        let group = gio::SimpleActionGroup::new();
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("snapshot", None);
        act.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.save_snapshot()
            }
        });
        group.add_action(&act);
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("hd", None);
        act.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.hd.set_active(true)
            }
        });
        group.add_action(&act);
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("sd", None);
        act.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.sd.set_active(true)
            }
        });
        group.add_action(&act);
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("diagnostics", None);
        act.connect_activate(move |_, _| {
            let Some(t) = weak.upgrade() else { return };
            if let Some(cam) = t.cam.borrow().clone() {
                crate::ui::diagnostics::camera(&t.app, &cam);
            }
        });
        group.add_action(&act);
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("enlarge", None);
        act.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade()
                && let Some(f) = t.on_enlarge.borrow().as_ref()
            {
                f();
            }
        });
        group.add_action(&act);
        let weak = Rc::downgrade(self);
        self.zoom_reset.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.reset_zoom()
            }
        });
        self.zoom_reset.set_enabled(false);
        group.add_action(&self.zoom_reset);
        let weak = Rc::downgrade(self);
        let act = gio::SimpleAction::new("remove", None);
        act.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.close.emit_clicked()
            }
        });
        group.add_action(&act);
        self.root.insert_action_group("tile", Some(&group));

        let menu = gio::Menu::new();
        let view = gio::Menu::new();
        view.append(Some("Full resolution (HD)"), Some("tile.hd"));
        view.append(Some("Sub stream (SD)"), Some("tile.sd"));
        if self.mode == Mode::Live {
            view.append(Some("Enlarge / restore"), Some("tile.enlarge"));
        }
        view.append(Some("Reset zoom"), Some("tile.zoom-reset"));
        menu.append_section(None, &view);
        let other = gio::Menu::new();
        other.append(Some("Save snapshot"), Some("tile.snapshot"));
        other.append(Some("Diagnostics…"), Some("tile.diagnostics"));
        other.append(Some("Remove"), Some("tile.remove"));
        menu.append_section(None, &other);
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(&self.root);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        let click = gtk::GestureClick::builder().button(3).build();
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |_, _, x, y| {
            let Some(t) = weak.upgrade() else { return };
            if t.cam.borrow().is_none() {
                return;
            }
            popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            popover.popup();
        });
        self.root.add_controller(click);
    }

    /// Scroll zooms around the pointer, drag pans while zoomed.
    fn wire_zoom(self: &Rc<Self>) {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |_, _, dy| {
            let Some(t) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if t.player.borrow().is_none() {
                return glib::Propagation::Proceed;
            }
            let (x, y) = t.pointer.get();
            let p = t
                .root
                .compute_point(&t.zoom, &gtk::graphene::Point::new(x as f32, y as f32))
                .map(|p| (p.x() as f64, p.y() as f64))
                .unwrap_or((x, y));
            let z = t.zoom.zoom() * 1.25f64.powf(-dy);
            t.zoom.zoom_at(if z < 1.05 { 1.0 } else { z }, p.0, p.1);
            t.update_zoom();
            glib::Propagation::Stop
        });
        self.root.add_controller(scroll);

        let drag = gtk::GestureDrag::new();
        let from = Rc::new(Cell::new((0.0, 0.0)));
        let (weak, f) = (Rc::downgrade(self), from.clone());
        drag.connect_drag_begin(move |_, _, _| {
            if let Some(t) = weak.upgrade() {
                f.set(t.zoom.origin());
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(t) = weak.upgrade().filter(|t| t.zoom.zoom() > 1.0) else {
                return;
            };
            t.zoom.set_cursor_from_name(Some("grabbing"));
            t.zoom.pan_from(from.get(), dx, dy);
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(t) = weak.upgrade().filter(|t| t.zoom.zoom() > 1.0) {
                t.zoom.set_cursor_from_name(Some("grab"));
            }
        });
        self.root.add_controller(drag);

        let weak = Rc::downgrade(self);
        self.zoom_badge.connect_clicked(move |_| {
            if let Some(t) = weak.upgrade() {
                t.reset_zoom();
            }
        });
    }

    pub fn reset_zoom(&self) {
        self.zoom.reset();
        self.update_zoom();
    }

    fn update_zoom(&self) {
        let z = self.zoom.zoom();
        self.zoom_badge.set_label(&format!("{z:.1}×"));
        self.zoom_badge.set_visible(z > 1.0);
        self.zoom_reset.set_enabled(z > 1.0);
    }

    pub fn audio_on(&self) -> bool {
        self.audio.is_active()
    }

    /// Turns sound on or off (the button stays hidden for streams without audio).
    pub fn set_audio(&self, on: bool) {
        self.audio.set_active(on);
    }

    fn update_bar(&self) {
        let has_cam = self.cam.borrow().is_some();
        self.caption.set_visible(has_cam);
        // Keep it up while the PTZ popover is open: the pointer has left the tile for the popover.
        self.bar
            .set_reveal_child(has_cam && (self.hovered.get() || self.ptz.is_active()));
    }

    pub fn stream(&self) -> Stream {
        if self.hd.is_active() {
            Stream::Main
        } else {
            Stream::Sub
        }
    }

    /// Sets the stream without restarting video (used before a camera is assigned).
    pub fn set_main_stream(&self, main: bool) {
        if main {
            self.hd.set_active(true)
        } else {
            self.sd.set_active(true)
        }
    }

    /// Shows `cam` (live: starts streaming; playback: waits for `play_replay`).
    pub fn set_cam(self: &Rc<Self>, cam: Option<Cam>) {
        self.stop();
        if *self.cam.borrow() != cam {
            self.audio.set_active(false);
            self.reset_zoom();
            self.software.set(false);
            self.reset_quality();
            self.restarts.set(0);
            self.set_ptz(None);
        }
        *self.cam.borrow_mut() = cam.clone();
        self.placeholder.set_visible(cam.is_none());
        self.update_bar();
        if cam.is_none() {
            self.live_badge.set_visible(false);
            return;
        }
        self.refresh_label();
        if self.mode == Mode::Live {
            self.play_live();
        }
    }

    /// Updates titles and the PTZ button once the NVR has reported channel names and types.
    pub fn refresh_label(self: &Rc<Self>) {
        let Some(cam) = self.cam.borrow().clone() else {
            return;
        };
        let ch = self
            .app
            .sites
            .get(&cam.site)
            .and_then(|s| s.channel(cam.channel));
        self.name
            .set_label(&self.app.channel_name(&cam.site, cam.channel));
        self.site.set_label(&self.app.site_name(&cam.site));
        self.root.set_tooltip_text(Some(&self.app.cam_label(&cam)));
        let is_ptz = self.mode == Mode::Live && ch.is_some() && self.app.ptz(&cam).0;
        self.set_ptz(is_ptz.then_some(cam));
    }

    /// Shows PTZ controls for `cam`, rebuilding the popover when it was made for another camera.
    fn set_ptz(self: &Rc<Self>, cam: Option<Cam>) {
        if *self.ptz_for.borrow() == cam {
            return;
        }
        self.ptz.set_visible(cam.is_some());
        self.ptz
            .set_popover(cam.as_ref().map(|c| self.ptz_popover(c)).as_ref());
        *self.ptz_for.borrow_mut() = cam;
    }

    pub fn set_status(&self, text: &str, error: bool) {
        self.set_state(text, error, false);
    }

    fn set_state(&self, text: &str, error: bool, busy: bool) {
        if error {
            self.status.set_label(&app::short_error(text));
            self.status_box.set_tooltip_text(Some(text));
        } else {
            self.status.set_label(text);
            self.status_box.set_tooltip_text(None);
        }
        self.status_box.set_visible(!text.is_empty() || busy);
        self.spinner.set_visible(busy);
        self.retry.set_visible(error && self.cam.borrow().is_some());
        if error {
            self.status_box.add_css_class("error");
        } else {
            self.status_box.remove_css_class("error");
        }
    }

    pub fn stop(&self) {
        if let Some(cancel) = self.pending.borrow_mut().take() {
            cancel.cancel();
        }
        self.request.set(self.request.get() + 1);
        self.ready.set(false);
        self.started_at.set(None);
        self.player.borrow_mut().take();
        self.media.borrow_mut().take();
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.replay_start.set(None);
        self.replay_end.set(None);
        self.info.set_visible(false);
        self.live_badge.set_visible(false);
        self.audio.set_visible(false);
        self.set_status("", false);
    }

    /// Reconnects the stream: live from now, a replay from where it is (or last started).
    pub fn reload(self: &Rc<Self>) {
        self.software.set(false);
        self.reset_quality();
        self.restarts.set(0);
        match self.mode {
            Mode::Live => self.play_live(),
            Mode::Playback => {
                if let Some(s) = self
                    .wall_time()
                    .map(|t| t as i64)
                    .or(self.last_replay.get())
                {
                    self.play_replay(s);
                }
            }
        }
    }

    fn reset_quality(&self) {
        self.reduced.set(false);
        self.hd.set_label("HD");
    }

    pub fn play_live(self: &Rc<Self>) {
        self.play_live_with(false);
    }

    /// Starts live video. `keep_picture` leaves the current frame up until the new stream is ready.
    fn play_live_with(self: &Rc<Self>, keep_picture: bool) {
        if self.suspended.get() {
            return;
        }
        let Some(cam) = self.cam.borrow().clone() else {
            return;
        };
        let stream = if self.reduced.get() {
            Stream::Sub
        } else {
            self.stream()
        };
        let ch = cam.channel;
        self.start(
            cam,
            move |site| async move { site.client.live_stream_url(ch, stream).await },
            true,
            None,
            keep_picture,
        );
    }

    pub fn play_replay(self: &Rc<Self>, start: i64) {
        let Some(cam) = self.cam.borrow().clone() else {
            return;
        };
        let stream = self.stream();
        let end = (start + REPLAY_WINDOW).min(now());
        let ch = cam.channel;
        self.last_replay.set(Some(start));
        self.start(
            cam,
            move |site| async move { site.client.record_url(ch, start, end, stream).await },
            false,
            Some((start, end)),
            false,
        );
    }

    /// Waits before the next automatic live restart, longer after each failure in a row.
    /// A new request number silences the current player's events and freeze watch; any user
    /// action (retry, stream change, new camera) supersedes the pending restart the same way.
    fn restart_live_later(self: &Rc<Self>, error: Option<&str>) {
        let n = self.restarts.get();
        self.restarts.set(n.saturating_add(1));
        let delay = retry_delay(n);
        if reduce_quality(
            n,
            self.stream() == Stream::Main,
            self.app.cfg.borrow().layout,
            self.restore.is_visible(),
            self.reduced.get(),
        ) {
            self.reduced.set(true);
            self.hd.set_label("HD → SD");
        } else if self.reduced.get() {
            self.reset_quality();
        }
        match error {
            Some(msg) => {
                self.set_state(msg, true, false);
                self.status.set_label(&format!(
                    "{} · retrying in {delay} s",
                    app::short_error(msg)
                ));
            }
            None => self.set_state(&format!("Retrying in {delay} s"), true, false),
        }
        let weak = Rc::downgrade(self);
        let req = self.request.get() + 1;
        self.request.set(req);
        glib::timeout_add_seconds_local_once(delay, move || {
            if let Some(t) = weak.upgrade().filter(|t| t.request.get() == req) {
                if let Some(site) = t
                    .cam
                    .borrow()
                    .as_ref()
                    .and_then(|cam| t.app.sites.get(&cam.site))
                {
                    site.live_restarts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                t.play_live();
            }
        });
    }

    fn start<F, Fut>(
        self: &Rc<Self>,
        cam: Cam,
        url: F,
        live: bool,
        replay: Option<(i64, i64)>,
        keep_picture: bool,
    ) where
        F: FnOnce(std::sync::Arc<crate::sites::Site>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = lapi::Result<String>> + Send + 'static,
    {
        let keep_picture = keep_picture && self.player.borrow().is_some();
        if keep_picture {
            // Leave the current picture, and its freeze watch, up until the new stream is ready.
            if let Some(cancel) = self.pending.borrow_mut().take() {
                cancel.cancel();
            }
            self.upgrade.set(self.upgrade.get() + 1);
        } else {
            self.stop();
        }
        self.ended.set(false);
        self.started_at.set(Some(Instant::now()));
        let req = self.request.get();
        let upgrade = self.upgrade.get();
        let Some(site) = self.app.sites.get(&cam.site) else {
            if keep_picture {
                tracing::warn!("site not connected; keeping the current picture");
                return;
            }
            self.fail("Site not connected", live);
            return;
        };
        if !keep_picture {
            self.set_state("", false, true);
        }
        let weak = Rc::downgrade(self);
        let cancel = tokio_util::sync::CancellationToken::new();
        *self.pending.borrow_mut() = Some(cancel.clone());
        let fetch = async move {
            let _slot = site
                .stream_starts
                .acquire()
                .await
                .map_err(|e| e.to_string())?;
            let u = url(site.clone()).await.map_err(|e| format!("NVR: {e}"))?;
            site.media(u, None, false)
                .await
                .map_err(|e| format!("{e:#}"))
        };
        let bounded = async move {
            let run =
                cancel.run_until_cancelled(tokio::time::timeout(Duration::from_secs(60), fetch));
            match futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run)).await {
                Ok(result) => result
                    .ok_or_else(|| "cancelled".to_string())?
                    .map_err(|_| "stream setup timed out".to_string())?,
                Err(_) => Err("stream setup panicked".to_string()),
            }
        };
        spawn_bg(bounded, move |r| {
            let Some(t) = weak.upgrade() else { return };
            if t.request.get() != req || (keep_picture && t.upgrade.get() != upgrade) {
                return;
            }
            let media = match r {
                Some(Ok(m)) => m,
                Some(Err(e)) if keep_picture && t.player.borrow().is_some() => {
                    tracing::warn!(error = %e, "could not raise stream quality");
                    return;
                }
                Some(Err(e)) => return t.fail(&e, live),
                None if keep_picture && t.player.borrow().is_some() => return,
                None => return t.fail("stream setup stopped", live),
            };
            let weak2 = Rc::downgrade(&t);
            let play_req = if keep_picture { req + 1 } else { req };
            let player = Player::new(
                &media.url,
                &media.creds,
                live,
                t.software.get(),
                move |ev| {
                    let Some(t) = weak2.upgrade() else { return };
                    if t.request.get() != play_req {
                        return;
                    }
                    t.on_event(ev, live);
                },
            );
            match player {
                Ok(p) => {
                    if keep_picture {
                        t.request.set(play_req);
                    }
                    t.picture.set_paintable(Some(&p.paintable));
                    if live {
                        t.watch_for_freeze(play_req);
                    }
                    t.replay_start.set(replay.map(|r| r.0));
                    t.replay_end.set(replay.map(|r| r.1));
                    *t.player.borrow_mut() = Some(p);
                    *t.media.borrow_mut() = Some(media);
                }
                Err(e) if keep_picture && t.player.borrow().is_some() => {
                    tracing::warn!(error = %e, "could not raise stream quality");
                }
                Err(e) => t.fail(&format!("{e:#}"), live),
            }
        });
    }

    /// Shows a failed start; a live stream tries again after a while, as it does when it drops.
    fn fail(self: &Rc<Self>, msg: &str, live: bool) {
        if live {
            self.restart_live_later(Some(msg));
        } else {
            self.set_status(msg, true);
        }
    }

    /// Restarts the live stream of request `req` once frames stop arriving: a camera or relay
    /// can keep the connection open without sending video, which no error ever reports.
    fn watch_for_freeze(self: &Rc<Self>, req: u64) {
        let weak = Rc::downgrade(self);
        let (mut seen, mut since) = (0u64, Instant::now());
        let mut first_frame = None;
        glib::timeout_add_local(Duration::from_secs(2), move || {
            let Some(t) = weak.upgrade().filter(|t| t.request.get() == req) else {
                return glib::ControlFlow::Break;
            };
            let Some(frames) = t.player.borrow().as_ref().map(|p| p.frames()) else {
                return glib::ControlFlow::Break;
            };
            if frames != seen {
                if first_frame.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(20)
                {
                    // Short bursts during a flapping connection should not reset backoff.
                    t.restarts.set(0);
                }
                (seen, since) = (frames, Instant::now());
                return glib::ControlFlow::Continue;
            }
            let limit = if frames == 0 {
                NO_FIRST_FRAME_AFTER
            } else {
                FROZEN_AFTER
            };
            if since.elapsed() < limit {
                return glib::ControlFlow::Continue;
            }
            let cam = t.cam.borrow().clone();
            tracing::warn!(site = ?cam.as_ref().map(|c| &c.site), channel = ?cam.as_ref().map(|c| c.channel), frames, "live stream frozen, restarting");
            let hardware = t
                .player
                .borrow()
                .as_ref()
                .is_some_and(Player::uses_hardware);
            if hardware && !t.software.get() {
                t.retry_software(true);
            } else {
                t.restart_live_later(None);
            }
            glib::ControlFlow::Break
        });
    }

    fn retry_software(self: &Rc<Self>, live: bool) {
        self.software.set(true);
        let resume = self
            .wall_time()
            .map(|v| v as i64)
            .or(self.last_replay.get());
        let weak = Rc::downgrade(self);
        let req = self.request.get().wrapping_add(1);
        self.request.set(req);
        glib::idle_add_local_once(move || {
            let Some(t) = weak.upgrade().filter(|t| t.request.get() == req) else {
                return;
            };
            if live {
                t.play_live();
            } else if let Some(start) = resume {
                t.play_replay(start);
            }
        });
    }

    fn on_event(self: &Rc<Self>, ev: Event, live: bool) {
        match ev {
            Event::Playing => {
                self.set_status("", false);
                self.live_badge.set_visible(live);
                self.ready.set(true);
                if let Some(at) = self.started_at.get() {
                    self.startup.set(at.elapsed().as_secs_f64());
                }
                // Caps settle a moment after PLAYING; read the size then.
                let weak = Rc::downgrade(self);
                let req = self.request.get();
                glib::timeout_add_local_once(Duration::from_millis(800), move || {
                    let Some(t) = weak.upgrade().filter(|t| t.request.get() == req) else {
                        return;
                    };
                    if let Some(info) = t.player.borrow().as_ref().and_then(|p| p.video_info()) {
                        t.info.set_label(&info.label());
                        t.info.set_visible(true);
                    }
                });
                if !live {
                    // Speed and pause only take once the stream has prerolled.
                    if let Some(p) = self.player.borrow().as_ref() {
                        if self.wanted_rate.get() != 1.0 {
                            p.set_rate(self.wanted_rate.get());
                        }
                        if self.paused.get() {
                            p.set_paused(true);
                        }
                    }
                    if let Some(f) = self.on_playing.borrow().as_ref() {
                        f();
                    }
                }
            }
            Event::Buffering(p) if p < 100 => {
                self.set_state(&format!("Buffering {p}%"), false, true)
            }
            Event::Buffering(_) => self.set_status("", false),
            Event::HardwareFailed => self.retry_software(live),
            Event::Error(msg) => {
                self.live_badge.set_visible(false);
                // Cameras and NVRs drop streams now and then: live retries after a while.
                self.fail(&msg, live);
            }
            Event::HasAudio => {
                self.audio.set_visible(true);
                // Sound stays on across reconnects and stream changes.
                if self.audio.is_active()
                    && let Some(Err(e)) = self.player.borrow().as_ref().map(|p| p.set_audio(true))
                {
                    tracing::warn!(error = %e, "could not restore sound");
                }
            }
            Event::AudioFailed(msg) => {
                self.app.toast(format!("No sound: {msg}"));
                self.audio.set_active(false);
            }
            Event::Ended => {
                if live {
                    self.restart_live_later(None);
                    return;
                }
                // A long recording is fetched in windows: carry on with the next one when this
                // one ran to its end (an early stop means the recording itself ended).
                if let (Some(start), Some(end)) = (self.replay_start.get(), self.replay_end.get())
                    && end == start + REPLAY_WINDOW
                    && end < now() - 5
                    && self.wall_time().is_none_or(|t| t >= (end - 60) as f64)
                {
                    self.play_replay(end);
                    return;
                }
                self.ended.set(true);
                self.set_status("End of recording", false);
                if let Some(f) = self.on_ended.borrow().as_ref() {
                    f();
                }
            }
        }
    }

    /// Saves the frame on screen to ~/Pictures/Alibi VMS.
    fn save_snapshot(&self) {
        let Some(cam) = self.cam.borrow().clone() else {
            return;
        };
        let Some(tex) = self
            .player
            .borrow()
            .as_ref()
            .and_then(|p| p.current_frame())
        else {
            self.app.toast("No picture to save yet");
            return;
        };
        let when = self.wall_time().map(|t| t as i64).unwrap_or_else(now);
        let dir = glib::user_special_dir(glib::UserDirectory::Pictures)
            .unwrap_or_else(glib::home_dir)
            .join("Alibi VMS");
        let label = crate::download::sanitize(&self.app.cam_label(&cam));
        let stamp = app::local(when)
            .and_then(|d| d.format("%Y-%m-%d %H.%M.%S").ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let path = dir.join(format!("{} {}.png", label.trim(), stamp));
        // PNG encoding of a full frame takes a while: off the main thread. The texture is immutable.
        let (p, d) = (path.clone(), dir.clone());
        let encode = async move {
            tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
                tex.save_to_png(&p).map_err(|e| e.to_string())?;
                crate::config::restrict_file(&p);
                Ok(())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        };
        let app = self.app.clone();
        spawn_bg(encode, move |r| match r {
            Some(Ok(())) => {
                let toast = adw::Toast::builder()
                    .title(format!("Snapshot saved to {}", dir.display()))
                    .button_label("Open")
                    .timeout(5)
                    .build();
                let win = app.window.clone();
                toast.connect_button_clicked(move |_| {
                    gtk::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
                        Some(&win),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                });
                app.toasts.add_toast(toast);
            }
            Some(Err(e)) => app.toast(format!("Could not save snapshot: {e}")),
            None => app.toast("Could not save snapshot"),
        });
    }

    /// Wall-clock UTC second currently on screen (playback only).
    pub fn wall_time(&self) -> Option<f64> {
        let start = self.replay_start.get()?;
        let pos = self.player.borrow().as_ref()?.position()?;
        Some(start as f64 + pos)
    }

    /// A stream is up and has not reached the end of its recording.
    pub fn is_playing(&self) -> bool {
        self.player.borrow().is_some() && !self.ended.get()
    }

    /// The current stream has reached PLAYING.
    pub fn is_ready(&self) -> bool {
        self.ready.get()
    }

    /// Seconds the last stream took from request to PLAYING.
    pub fn startup_secs(&self) -> f64 {
        self.startup.get()
    }

    /// Pauses or resumes; remembered, so a stream started later comes up in the same state.
    pub fn set_paused(&self, paused: bool) {
        self.paused.set(paused);
        if let Some(p) = self.player.borrow().as_ref().filter(|_| self.ready.get()) {
            p.set_paused(paused);
        }
    }

    /// Sets the replay speed; applied now if the stream is up, else once it is.
    pub fn set_rate(&self, rate: f64) {
        self.wanted_rate.set(rate);
        if let Some(p) = self.player.borrow().as_ref().filter(|_| self.ready.get()) {
            p.set_rate(rate);
        }
    }

    /// Shown alone in Live: offer the way back to the grid.
    /// Hidden tiles are marked at once; the caller stops their streams after the layout paints.
    pub fn set_enlarged(self: &Rc<Self>, enlarged: bool, hidden: bool, active: bool) {
        self.restore.set_visible(enlarged);
        if hidden {
            self.suspended.set(true);
            return;
        }
        let was_suspended = self.suspended.replace(false);
        if !active || self.cam.borrow().is_none() {
            return;
        }
        let showing = self.player.borrow().is_some();
        if was_suspended && !showing {
            if enlarged {
                self.reset_quality();
            }
            self.play_live();
        } else if enlarged && self.reduced.get() {
            self.reset_quality();
            self.play_live_with(showing);
        }
    }

    /// Stops a tile that is still hidden after an enlarge. A quick restore leaves it playing.
    pub fn stop_if_suspended(&self) {
        if self.suspended.get() {
            self.stop();
        }
    }

    pub fn set_selected(&self, selected: bool) {
        if selected {
            self.root.add_css_class("selected");
        } else {
            self.root.remove_css_class("selected");
        }
    }

    fn ptz_popover(self: &Rc<Self>, cam: &Cam) -> gtk::Popover {
        let grid = gtk::Grid::builder()
            .row_spacing(4)
            .column_spacing(4)
            .build();
        let speed = gtk::Scale::with_range(gtk::Orientation::Horizontal, 1.0, 9.0, 1.0);
        speed.set_value(5.0);
        speed.set_hexpand(true);
        let link = PtzLink::new(&self.app, cam);
        let layout = [
            [
                Some((PtzAction::LeftUp, "↖")),
                Some((PtzAction::Up, "↑")),
                Some((PtzAction::RightUp, "↗")),
            ],
            [
                Some((PtzAction::Left, "←")),
                None,
                Some((PtzAction::Right, "→")),
            ],
            [
                Some((PtzAction::LeftDown, "↙")),
                Some((PtzAction::Down, "↓")),
                Some((PtzAction::RightDown, "↘")),
            ],
        ];
        for (r, row) in layout.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                let b = match cell {
                    Some((action, label)) => ptz_button(&link, *action, label, &speed),
                    None => {
                        let stop = gtk::Button::with_label("■");
                        let link = link.clone();
                        stop.connect_clicked(move |_| link.stop_all());
                        stop
                    }
                };
                grid.attach(&b, c as i32, r as i32, 1, 1);
            }
        }
        let side = gtk::Box::new(gtk::Orientation::Vertical, 4);
        for (action, label) in [
            (PtzAction::ZoomIn, "Zoom +"),
            (PtzAction::ZoomOut, "Zoom −"),
            (PtzAction::FocusNear, "Focus near"),
            (PtzAction::FocusFar, "Focus far"),
        ] {
            side.append(&ptz_button(&link, action, label, &speed));
        }
        let presets = gtk::DropDown::from_strings(&["Presets…"]);
        let preset_ids: Rc<RefCell<Vec<u32>>> = Rc::default();
        {
            let (site_id, ch, presets, ids) = (
                cam.site.clone(),
                cam.channel,
                presets.clone(),
                preset_ids.clone(),
            );
            let app = self.app.clone();
            let generation = app.sites.generation();
            if let Some(site) = app.sites.get(&site_id) {
                spawn_bg(async move { site.client.ptz_presets(ch).await }, move |r| {
                    if app.sites.generation() != generation {
                        return;
                    }
                    if let Some(Ok(list)) = r {
                        let mut names = vec!["Presets…".to_string()];
                        names.extend(list.iter().map(|p| {
                            if p.name.is_empty() {
                                format!("Preset {}", p.id)
                            } else {
                                p.name.clone()
                            }
                        }));
                        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                        presets.set_model(Some(&gtk::StringList::new(&refs)));
                        *ids.borrow_mut() = list.iter().map(|p| p.id).collect();
                    }
                });
            }
        }
        {
            let (app, cam, ids) = (self.app.clone(), cam.clone(), preset_ids.clone());
            presets.connect_selected_notify(move |d| {
                let i = d.selected() as usize;
                if i == 0 {
                    return;
                }
                if let (Some(id), Some(site)) =
                    (ids.borrow().get(i - 1).copied(), app.sites.get(&cam.site))
                {
                    let (app2, ch, generation) = (app.clone(), cam.channel, app.sites.generation());
                    spawn_bg(
                        async move { site.client.ptz_goto_preset(ch, id).await },
                        move |r| {
                            if app2.sites.generation() != generation {
                                return;
                            }
                            match r {
                                Some(Err(e)) => app2.toast(format!("Preset failed: {e}")),
                                None => app2.toast("Preset failed"),
                                Some(Ok(())) => {}
                            }
                        },
                    );
                }
                d.set_selected(0);
            });
        }
        side.append(&presets);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        top.append(&grid);
        top.append(&side);
        body.append(&top);
        let sp = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sp.append(&gtk::Label::new(Some("Speed")));
        sp.append(&speed);
        body.append(&sp);
        body.set_margin_top(6);
        body.set_margin_bottom(6);
        body.set_margin_start(6);
        body.set_margin_end(6);
        let popover = gtk::Popover::builder().child(&body).build();
        // A motion still held when the popover goes away must not run on.
        popover.connect_closed(move |_| link.release());
        popover
    }
}

/// A button that moves while held and stops on release.
fn ptz_button(
    link: &Rc<PtzLink>,
    action: PtzAction,
    label: &str,
    speed: &gtk::Scale,
) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    // Ahead of the button's own click gesture, which would otherwise claim the press and leave
    // this one without its release.
    let press = gtk::GestureClick::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    {
        let (link, speed, b) = (link.clone(), speed.clone(), b.downgrade());
        press.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            let Some(b) = b.upgrade() else { return };
            b.set_state_flags(gtk::StateFlags::ACTIVE, false);
            link.start(action, speed.value() as u8);
        });
    }
    {
        let (link, b) = (link.clone(), b.downgrade());
        press.connect_released(move |_, _, _, _| {
            if let Some(b) = b.upgrade() {
                b.unset_state_flags(gtk::StateFlags::ACTIVE);
            }
            link.release();
        });
    }
    {
        let (link, b) = (link.clone(), b.downgrade());
        press.connect_cancel(move |_, _| {
            if let Some(b) = b.upgrade() {
                b.unset_state_flags(gtk::StateFlags::ACTIVE);
            }
            link.release();
        });
    }
    b.add_controller(press);
    b
}

enum PtzCmd {
    Start(PtzAction, u8),
    /// `None` stops everything.
    Stop(Option<PtzAction>),
}

/// One camera's PTZ commands, sent one at a time in the order given: sent independently, a quick
/// tap's stop could reach the NVR before its start and leave the camera moving.
struct PtzLink {
    app: Rc<App>,
    cam: Cam,
    tx: tokio::sync::mpsc::UnboundedSender<(std::sync::Arc<crate::sites::Site>, PtzCmd)>,
    /// The motion currently held.
    moving: Cell<Option<PtzAction>>,
    /// The last motion started, which the stop button ends.
    last: Cell<Option<PtzAction>>,
}

impl Drop for PtzLink {
    fn drop(&mut self) {
        self.release();
    }
}

impl PtzLink {
    fn new(app: &Rc<App>, cam: &Cam) -> Rc<Self> {
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(std::sync::Arc<crate::sites::Site>, PtzCmd)>();
        let (err_tx, mut err_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let ch = cam.channel;
        app::rt().spawn(async move {
            while let Some((site, cmd)) = rx.recv().await {
                let r = match cmd {
                    PtzCmd::Start(a, speed) => site.client.ptz_start(ch, a, speed).await,
                    PtzCmd::Stop(a) => {
                        // A lost stop leaves the camera moving: try it a few times.
                        let mut r = site.client.ptz_stop(ch, a).await;
                        for _ in 0..2 {
                            if r.is_ok() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            r = site.client.ptz_stop(ch, a).await;
                        }
                        r
                    }
                };
                if let Err(e) = r {
                    tracing::warn!(channel = ch, error = %e, "PTZ command failed");
                    let _ = err_tx.send(e.to_string());
                }
            }
        });
        let app2 = app.clone();
        glib::spawn_future_local(async move {
            while let Some(e) = err_rx.recv().await {
                app2.toast(format!("PTZ: {e}"));
            }
        });
        Rc::new(Self {
            app: app.clone(),
            cam: cam.clone(),
            tx,
            moving: Cell::default(),
            last: Cell::default(),
        })
    }

    fn send(&self, cmd: PtzCmd) {
        if let Some(site) = self.app.sites.get(&self.cam.site) {
            let _ = self.tx.send((site, cmd));
        }
    }

    fn start(&self, action: PtzAction, speed: u8) {
        self.moving.set(Some(action));
        self.last.set(Some(action));
        self.send(PtzCmd::Start(action, speed));
    }

    /// Stops the held motion, if any.
    fn release(&self) {
        if let Some(a) = self.moving.take() {
            self.send(PtzCmd::Stop(Some(a)));
        }
    }

    /// Stops the last motion with its own stop code, the same one a release sends; the NVR's
    /// all-stop, which can leave PTZ unresponsive, is only the fallback before anything moved.
    fn stop_all(&self) {
        self.moving.set(None);
        self.send(PtzCmd::Stop(self.last.get()));
    }
}

#[test]
fn reconnect_backoff_is_bounded() {
    assert_eq!(retry_delay(0), 5);
    assert_eq!(retry_delay(1), 10);
    assert_eq!(retry_delay(u32::MAX), 120);
}

#[test]
fn only_reduce_an_unstable_hd_grid_stream() {
    assert!(!reduce_quality(0, true, 16, false, false));
    assert!(reduce_quality(1, true, 9, false, false));
    assert!(!reduce_quality(2, true, 9, false, true));
    assert!(!reduce_quality(2, true, 9, true, false));
    assert!(!reduce_quality(2, true, 4, false, false));
    assert!(!reduce_quality(2, false, 16, false, false));
}

#[cfg(test)]
impl Tile {
    pub(super) fn decoded_frames(&self) -> u64 {
        self.player.borrow().as_ref().map_or(0, Player::frames)
    }
}
