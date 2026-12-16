mod icons;
mod render;

use ab_glyph::FontArc;
use anyhow::{anyhow, Result};
use cosmic_protocols::{
    toplevel_info::v1::client::{zcosmic_toplevel_handle_v1, zcosmic_toplevel_info_v1},
    toplevel_management::v1::client::zcosmic_toplevel_manager_v1,
};
use icons::{scale_window_capture_to_thumb, IconCache, RgbaThumb};
use render::{
    close_button_rect, compute_layout, load_system_font, premul_bgra_to_rgba_png,
    render_hud_premul_bgra, CardView, LayoutMetrics, THUMB_H, THUMB_W,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wayland_client::{
    backend::{ReadEventsGuard, WaylandError},
    event_created_child,
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1, ext_foreign_toplevel_list_v1,
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1, ext_image_capture_source_v1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
            ext_image_copy_capture_session_v1,
        },
    },
    wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const TRIGGER_KEYS: [u32; 4] = [
    56,  // KEY_LEFTALT
    100, // KEY_RIGHTALT
    125, // KEY_LEFTMETA (Super)
    126, // KEY_RIGHTMETA
];

/// Minimum age before proactively capturing a newly announced foreign toplevel.
/// Workaround for a fatal `cosmic-comp` compositor bug (`image_copy_capture/user_data.rs:199`):
/// Xwayland announces `X11Surface` on `MapNotify` BEFORE associating its Wayland `wl_surface`
/// (`WL_SURFACE_ID`). Calling `ext_image_copy_capture_manager_v1.create_session` while
/// `surface.wl_surface()` is `None` causes Smithay to reject the session without calling
/// `add_session`, and destroying that rejected session while the toplevel still exists panics
/// `cosmic-comp` on `Option::unwrap()`.
const XWAYLAND_SETTLE_DELAY: Duration = Duration::from_millis(650);
const OVERLAY_MIN_CAPTURE_AGE: Duration = Duration::from_millis(350);
const QUARANTINE_REAP_DELAY: Duration = Duration::from_millis(350);
const CAPTURE_BACKOFF_DELAY: Duration = Duration::from_millis(2000);

fn socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("cosmic-win-tab.sock")
}

struct ShmAlloc {
    fd: i32,
    ptr: *mut libc::c_void,
    len: usize,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

impl ShmAlloc {
    fn create<D>(
        shm: &wl_shm::WlShm,
        w: u32,
        h: u32,
        fmt: wl_shm::Format,
        qh: &QueueHandle<D>,
        udata: u64,
    ) -> Result<Self>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, u64> + 'static,
    {
        let stride = (w as usize) * 4;
        let len = stride * (h as usize);
        let cname = std::ffi::CString::new("cosmic_win_tab_shm").unwrap();
        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(anyhow!("memfd_create failed"));
        }
        if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
            unsafe {
                libc::close(fd);
            }
            return Err(anyhow!("ftruncate failed"));
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            unsafe {
                libc::close(fd);
            }
            return Err(anyhow!("mmap failed"));
        }
        let bfd = unsafe { BorrowedFd::borrow_raw(fd) };
        let pool = shm.create_pool(bfd, len as i32, qh, ());
        let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, qh, udata);
        Ok(Self {
            fd,
            ptr,
            len,
            pool,
            buffer,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.len) }
    }

    fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            if !self.ptr.is_null() && self.ptr != libc::MAP_FAILED {
                let _ = libc::munmap(self.ptr, self.len);
            }
            let _ = libc::close(self.fd);
        }
    }
}

struct TrackedWindow {
    uid: u64,
    ext_handle: ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    cosmic_handle: Option<zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1>,
    title: String,
    app_id: String,
    is_minimized: bool,
    is_activated: bool,
    closed: bool,
    mru_seq: u64,
    raw_w: u32,
    raw_h: u32,
    created_at: Instant,
    pending_settle_capture: bool,
    capture_backoff_until: Option<Instant>,
    thumb: Option<RgbaThumb>,
    last_thumb_at: Option<Instant>,
}

struct CaptureJob {
    win_uid: u64,
    src: ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    session_accepted: bool,
    frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    shm_alloc: Option<ShmAlloc>,
    buf_w: u32,
    buf_h: u32,
    shm_formats: Vec<wl_shm::Format>,
    is_bgra: bool,
    y_invert: bool,
    started_at: Instant,
}

/// Holds rejected `ExtImageCopyCaptureSessionV1` objects (where `cosmic-comp`'s
/// `capture_constraints` returned `None` so `ImageCopySessionsData` was never inserted
/// into `CosmicSurface::user_data()`). Destroying them only AFTER the toplevel has closed
/// ensures `Weak::upgrade()` in `cosmic-comp`'s `session_destroyed` returns `None` instead
/// of panicking `cosmic-comp` at `image_copy_capture/user_data.rs:199`.
struct QuarantinedSession {
    win_uid: u64,
    closed_at: Option<Instant>,
    session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
}

struct OverlaySession {
    wl_surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    configured: bool,
    order: Vec<u64>,
    layout: LayoutMetrics,
    selected: usize,
    hovered: Option<usize>,
    hovered_close: Option<usize>,
    pointer_xy: (f64, f64),
    held_triggers: HashSet<u32>,
    saw_keyboard_enter: bool,
    fast_tap_deadline: Option<Instant>,
    last_step_at: Instant,
}

impl OverlaySession {
    fn refresh_hover(&mut self) -> bool {
        let (new_hov, new_close) = if self.pointer_xy.0 < 0.0 || self.pointer_xy.1 < 0.0 {
            (None, None)
        } else {
            let mx = self.pointer_xy.0 as i32;
            let my = self.pointer_xy.1 as i32;
            let hov = self.layout.cards.iter().position(|r| {
                mx >= r.x && mx < r.x + r.w && my >= r.y && my < r.y + r.h
            });
            let c_hov = hov.filter(|&idx| {
                let cb = close_button_rect(&self.layout.cards[idx]);
                mx >= cb.x && mx < cb.x + cb.w && my >= cb.y && my < cb.y + cb.h
            });
            (hov, c_hov)
        };
        let changed = new_hov != self.hovered || new_close != self.hovered_close;
        self.hovered = new_hov;
        self.hovered_close = new_close;
        changed
    }
}

enum OverlayAction {
    Commit(u64),
    Cancel,
}

struct DaemonState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    inhibit_mgr: Option<
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    >,
    ext_list: Option<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1>,
    top_src_mgr: Option<
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    >,
    cap_mgr: Option<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1>,
    cosmic_info: Option<zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1>,
    cosmic_info_ver: u32,
    cosmic_mgr: Option<zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1>,

    next_uid: u64,
    mru_clock: u64,
    startup_discovery: bool,
    windows: Vec<TrackedWindow>,

    capture_queue: VecDeque<u64>,
    active_capture: Option<CaptureJob>,
    quarantined_sessions: Vec<QuarantinedSession>,

    next_buf_id: u64,
    live_hud_buffers: HashMap<u64, ShmAlloc>,

    overlay: Option<OverlaySession>,
    pending_overlay_action: Option<OverlayAction>,
    needs_repaint: bool,
    shift_down: bool,

    font: Option<FontArc>,
    icons: IconCache,
}

impl DaemonState {
    fn new() -> Self {
        let font = load_system_font();
        let icons = IconCache::new(font.clone());
        Self {
            compositor: None,
            shm: None,
            seat: None,
            keyboard: None,
            pointer: None,
            layer_shell: None,
            inhibit_mgr: None,
            ext_list: None,
            top_src_mgr: None,
            cap_mgr: None,
            cosmic_info: None,
            cosmic_info_ver: 0,
            cosmic_mgr: None,
            next_uid: 1,
            mru_clock: 10,
            startup_discovery: true,
            windows: Vec::new(),
            capture_queue: VecDeque::new(),
            active_capture: None,
            quarantined_sessions: Vec::new(),
            next_buf_id: 1,
            live_hud_buffers: HashMap::new(),
            overlay: None,
            pending_overlay_action: None,
            needs_repaint: false,
            shift_down: false,
            font,
            icons,
        }
    }

    fn attach_missing_cosmic_handles(&mut self, qh: &QueueHandle<Self>) {
        let Some(ref info) = self.cosmic_info else {
            return;
        };
        if self.cosmic_info_ver < 2 {
            return;
        }
        for w in &mut self.windows {
            if !w.closed && w.cosmic_handle.is_none() {
                let ch = info.get_cosmic_toplevel(&w.ext_handle, qh, w.uid);
                w.cosmic_handle = Some(ch);
            }
        }
    }

    fn is_window_switcher_visible(w: &TrackedWindow) -> bool {
        if w.closed || w.app_id == "cosmic-win-tab" {
            return false;
        }
        if w.title.is_empty() && w.app_id.is_empty() {
            return false;
        }
        let t = w.title.trim();
        if t.eq_ignore_ascii_case("Wine System Tray") {
            return false;
        }
        // Filter untitled Steam/Wine/Proton splash & systray helper windows
        if t.is_empty() {
            if w.app_id.eq_ignore_ascii_case("steam") || w.app_id.starts_with("steam_app_") {
                return false;
            }
            if w.raw_w > 0 && w.raw_h > 0 && (w.raw_h < 90 || w.raw_w < 120) {
                return false;
            }
        }
        true
    }

    fn is_capture_ready(w: &TrackedWindow, min_age: Duration) -> bool {
        if !Self::is_window_switcher_visible(w) || w.is_minimized {
            return false;
        }
        if w.created_at.elapsed() < min_age {
            return false;
        }
        if let Some(until) = w.capture_backoff_until {
            if Instant::now() < until {
                return false;
            }
        }
        true
    }

    fn finish_or_quarantine_job(&mut self, job: CaptureJob) {
        if let Some(f) = job.frame {
            f.destroy();
        }
        if let Some(a) = job.shm_alloc {
            a.destroy();
        }
        job.src.destroy();

        if job.session_accepted {
            job.session.destroy();
        } else {
            let mut still_open = false;
            if let Some(w) = self.windows.iter_mut().find(|w| w.uid == job.win_uid && !w.closed) {
                still_open = true;
                w.capture_backoff_until = Some(Instant::now() + CAPTURE_BACKOFF_DELAY);
            }
            self.quarantined_sessions.push(QuarantinedSession {
                win_uid: job.win_uid,
                closed_at: if still_open { None } else { Some(Instant::now()) },
                session: job.session,
            });
        }
    }

    fn tick_settled_and_quarantined(&mut self) {
        let now = Instant::now();
        let mut ready_uids = Vec::new();
        for w in &mut self.windows {
            if w.pending_settle_capture && w.created_at.elapsed() >= XWAYLAND_SETTLE_DELAY {
                w.pending_settle_capture = false;
                if Self::is_capture_ready(w, XWAYLAND_SETTLE_DELAY) && w.thumb.is_none() {
                    ready_uids.push(w.uid);
                }
            }
        }
        for uid in ready_uids {
            self.enqueue_capture(uid, false);
        }

        self.quarantined_sessions.retain(|qs| {
            if let Some(closed_at) = qs.closed_at {
                if now.saturating_duration_since(closed_at) >= QUARANTINE_REAP_DELAY {
                    qs.session.destroy();
                    return false;
                }
            }
            true
        });
    }

    fn next_maintenance_timeout_ms(&self) -> Option<i32> {
        let now = Instant::now();
        let mut best: Option<Duration> = None;

        for w in &self.windows {
            if w.pending_settle_capture {
                let rem = XWAYLAND_SETTLE_DELAY
                    .saturating_sub(w.created_at.elapsed())
                    .saturating_add(Duration::from_millis(8));
                best = Some(best.map_or(rem, |b| b.min(rem)));
            }
        }
        for qs in &self.quarantined_sessions {
            if let Some(closed_at) = qs.closed_at {
                let elapsed = now.saturating_duration_since(closed_at);
                let rem = QUARANTINE_REAP_DELAY
                    .saturating_sub(elapsed)
                    .saturating_add(Duration::from_millis(10));
                best = Some(best.map_or(rem, |b| b.min(rem)));
            }
        }
        best.map(|d| (d.as_millis() as i32).clamp(1, 2000))
    }

    fn enqueue_capture(&mut self, uid: u64, front: bool) {
        if self.active_capture.as_ref().is_some_and(|c| c.win_uid == uid) {
            return;
        }
        if self.capture_queue.contains(&uid) {
            return;
        }
        if front {
            self.capture_queue.push_front(uid);
        } else {
            self.capture_queue.push_back(uid);
        }
    }

    fn pump_captures(&mut self, qh: &QueueHandle<Self>) {
        self.tick_settled_and_quarantined();

        if let Some(ref job) = self.active_capture {
            if job.started_at.elapsed() > Duration::from_millis(220) {
                if let Some(stale) = self.active_capture.take() {
                    self.finish_or_quarantine_job(stale);
                }
            } else {
                return;
            }
        }

        let (Some(ref top_src_mgr), Some(ref cap_mgr)) = (&self.top_src_mgr, &self.cap_mgr) else {
            self.capture_queue.clear();
            return;
        };

        let min_age = if self.overlay.is_some() {
            OVERLAY_MIN_CAPTURE_AGE
        } else {
            XWAYLAND_SETTLE_DELAY
        };

        while let Some(uid) = self.capture_queue.pop_front() {
            let Some(w) = self
                .windows
                .iter()
                .find(|w| w.uid == uid && Self::is_capture_ready(w, min_age))
            else {
                continue;
            };
            let src = top_src_mgr.create_source(&w.ext_handle, qh, uid);
            let session = cap_mgr.create_session(
                &src,
                ext_image_copy_capture_manager_v1::Options::empty(),
                qh,
                uid,
            );
            self.active_capture = Some(CaptureJob {
                win_uid: uid,
                src,
                session,
                session_accepted: false,
                frame: None,
                shm_alloc: None,
                buf_w: 0,
                buf_h: 0,
                shm_formats: Vec::new(),
                is_bgra: true,
                y_invert: false,
                started_at: Instant::now(),
            });
            break;
        }
    }

    fn sorted_switcher_windows(&self) -> Vec<u64> {
        let mut valid: Vec<&TrackedWindow> = self
            .windows
            .iter()
            .filter(|w| Self::is_window_switcher_visible(w))
            .collect();
        // Currently active window goes to slot 0, then descending MRU seq
        valid.sort_by(|a, b| {
            b.is_activated
                .cmp(&a.is_activated)
                .then_with(|| b.mru_seq.cmp(&a.mru_seq))
                .then_with(|| b.uid.cmp(&a.uid))
        });
        valid
            .into_iter()
            .take(render::MAX_CARDS)
            .map(|w| w.uid)
            .collect()
    }

    fn open_or_step(&mut self, step: isize, qh: &QueueHandle<Self>) {
        if let Some(ref mut ov) = self.overlay {
            if ov.last_step_at.elapsed() < Duration::from_millis(22) {
                return;
            }
            ov.last_step_at = Instant::now();
            ov.fast_tap_deadline = None;
            let n = ov.order.len();
            if n > 0 {
                let cur = ov.selected as isize;
                ov.selected = (cur + step).rem_euclid(n as isize) as usize;
                self.needs_repaint = true;
            }
            return;
        }

        let order = self.sorted_switcher_windows();
        if order.is_empty() {
            return;
        }

        // Queue fresh thumbnail captures for settled visible windows (active window first!)
        for &uid in order.iter().rev() {
            if let Some(w) = self
                .windows
                .iter()
                .find(|w| w.uid == uid && Self::is_capture_ready(w, OVERLAY_MIN_CAPTURE_AGE))
            {
                let stale = w
                    .last_thumb_at
                    .map(|t| t.elapsed() > Duration::from_millis(800))
                    .unwrap_or(true);
                if stale || w.is_activated {
                    self.enqueue_capture(uid, w.is_activated);
                }
            }
        }
        self.pump_captures(qh);

        let (Some(ref comp), Some(ref ls)) = (&self.compositor, &self.layer_shell) else {
            return;
        };

        let layout = compute_layout(order.len());
        let selected = if order.len() <= 1 {
            0
        } else if step >= 0 {
            1
        } else {
            order.len() - 1
        };

        let wl_surface = comp.create_surface(qh, ());
        let layer_surface = ls.get_layer_surface(
            &wl_surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "cosmic-win-tab".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(layout.surf_w, layout.surf_h);
        layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::empty());
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        );

        let inhibitor = match (&self.inhibit_mgr, &self.seat) {
            (Some(mgr), Some(seat)) => Some(mgr.inhibit_shortcuts(&wl_surface, seat, qh, ())),
            _ => None,
        };

        wl_surface.commit();

        self.overlay = Some(OverlaySession {
            wl_surface,
            layer_surface,
            inhibitor,
            configured: false,
            order,
            layout,
            selected,
            hovered: None,
            hovered_close: None,
            pointer_xy: (-1.0, -1.0),
            held_triggers: HashSet::new(),
            saw_keyboard_enter: false,
            fast_tap_deadline: None,
            last_step_at: Instant::now(),
        });
    }

    fn paint_overlay(&mut self, qh: &QueueHandle<Self>) {
        let Some(ref shm) = self.shm else { return };
        let Some(ref ov) = self.overlay else { return };
        if !ov.configured {
            return;
        }
        let shm_c = shm.clone();
        let surf_w = ov.layout.surf_w;
        let surf_h = ov.layout.surf_h;
        let order = ov.order.clone();
        let selected = ov.selected;
        let hovered = ov.hovered;
        let hovered_close = ov.hovered_close;

        let buf_id = self.next_buf_id;
        self.next_buf_id += 1;
        let Ok(mut alloc) = ShmAlloc::create(
            &shm_c,
            surf_w,
            surf_h,
            wl_shm::Format::Argb8888,
            qh,
            buf_id,
        ) else {
            return;
        };

        // Pre-resolve icons so we can borrow immutably for CardView
        let mut small_icons = Vec::with_capacity(order.len());
        let mut big_icons = Vec::with_capacity(order.len());
        for &uid in &order {
            if let Some(w) = self.windows.iter().find(|w| w.uid == uid) {
                small_icons.push(self.icons.get_icon(&w.app_id, &w.title, 24));
                big_icons.push(self.icons.get_icon(&w.app_id, &w.title, 64));
            } else {
                small_icons.push(self.icons.get_icon("app", "Window", 24));
                big_icons.push(self.icons.get_icon("app", "Window", 64));
            }
        }

        let mut app_names = Vec::with_capacity(order.len());
        for &uid in &order {
            if let Some(w) = self.windows.iter().find(|w| w.uid == uid) {
                let aname = self
                    .icons
                    .pretty_app_name(&w.app_id)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| friendly_app_name(&w.app_id));
                app_names.push(aname);
            } else {
                app_names.push(String::from("Window"));
            }
        }

        {
            let mut card_views = Vec::with_capacity(order.len());
            for (i, &uid) in order.iter().enumerate() {
                if let Some(w) = self.windows.iter().find(|w| w.uid == uid) {
                    card_views.push(CardView {
                        title: &w.title,
                        app_name: &app_names[i],
                        is_minimized: w.is_minimized,
                        icon: &small_icons[i],
                        thumb: w.thumb.as_ref(),
                        big_icon: &big_icons[i],
                    });
                }
            }
            if let Some(ref ov_now) = self.overlay {
                render_hud_premul_bgra(
                    alloc.as_mut_slice(),
                    &ov_now.layout,
                    &card_views,
                    selected.min(card_views.len().saturating_sub(1)),
                    hovered,
                    hovered_close,
                    self.font.as_ref(),
                );
            }
        }

        if let Some(ref ov_now) = self.overlay {
            ov_now.wl_surface.attach(Some(&alloc.buffer), 0, 0);
            ov_now
                .wl_surface
                .damage_buffer(0, 0, surf_w as i32, surf_h as i32);
            ov_now.wl_surface.commit();
        }
        self.live_hud_buffers.insert(buf_id, alloc);
        self.needs_repaint = false;
    }

    fn request_close_window(&mut self, uid: u64) {
        if let Some(ref mgr) = self.cosmic_mgr {
            if let Some(w) = self.windows.iter().find(|w| w.uid == uid && !w.closed) {
                if let Some(ref ch) = w.cosmic_handle {
                    mgr.close(ch);
                }
            }
        }
    }

    fn close_overlay_and_apply(&mut self, action: OverlayAction) {
        if let Some(ov) = self.overlay.take() {
            if let Some(inh) = ov.inhibitor {
                inh.destroy();
            }
            ov.layer_surface.destroy();
            ov.wl_surface.destroy();
        }
        self.needs_repaint = false;

        if let OverlayAction::Commit(uid) = action {
            if let (Some(ref mgr), Some(ref seat)) = (&self.cosmic_mgr, &self.seat) {
                if let Some(w) = self.windows.iter_mut().find(|w| w.uid == uid && !w.closed) {
                    if let Some(ref ch) = w.cosmic_handle {
                        if w.is_minimized {
                            mgr.unset_minimized(ch);
                        }
                        mgr.activate(ch, seat);
                    }
                    self.mru_clock += 1;
                    w.mru_seq = self.mru_clock;
                }
            }
        }
    }
}

fn friendly_app_name(app_id: &str) -> String {
    let tail = app_id.rsplit('.').next().unwrap_or(app_id).trim();
    if tail.is_empty() {
        return String::new();
    }
    let mut chars = tail.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Wayland Dispatch Implementations
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for DaemonState {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    st.compositor = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    st.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_seat" => {
                    st.seat = Some(reg.bind(name, version.min(7), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    st.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    st.inhibit_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_list_v1" => {
                    st.ext_list = Some(reg.bind(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    st.top_src_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "ext_image_copy_capture_manager_v1" => {
                    st.cap_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "zcosmic_toplevel_info_v1" => {
                    let v = version.min(3);
                    st.cosmic_info_ver = v;
                    st.cosmic_info = Some(reg.bind(name, v, qh, ()));
                }
                "zcosmic_toplevel_manager_v1" => {
                    st.cosmic_mgr = Some(reg.bind(name, version.min(4), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for DaemonState {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_surface::WlSurface, ()> for DaemonState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_shm::WlShm, ()> for DaemonState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for DaemonState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_buffer::WlBuffer, u64> for DaemonState {
    fn event(
        st: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        buf_id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) && *buf_id != 0 {
            if let Some(alloc) = st.live_hud_buffers.remove(buf_id) {
                alloc.destroy();
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for DaemonState {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && st.keyboard.is_none() {
                st.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && st.pointer.is_none() {
                st.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for DaemonState {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { fd, .. } => {
                drop(fd);
            }
            wl_keyboard::Event::Enter { keys, .. } => {
                let mut held = HashSet::new();
                let mut sh = false;
                for chunk in keys.chunks_exact(4) {
                    let kc = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    if TRIGGER_KEYS.contains(&kc) {
                        held.insert(kc);
                    }
                    if kc == 42 || kc == 54 {
                        sh = true;
                    }
                }
                st.shift_down = sh;
                if let Some(ref mut ov) = st.overlay {
                    ov.saw_keyboard_enter = true;
                    ov.held_triggers = held;
                    if ov.held_triggers.is_empty() {
                        // Fast flick of Alt+Tab finished before focus arrived: flash 115ms & commit
                        ov.fast_tap_deadline =
                            Some(Instant::now() + Duration::from_millis(115));
                    } else {
                        ov.fast_tap_deadline = None;
                    }
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                st.shift_down = (mods_depressed & 1) != 0;
                // Mod1 (Alt = 0x08) or Mod4 (Super = 0x40)
                if let Some(ref mut ov) = st.overlay {
                    if !ov.held_triggers.is_empty() && (mods_depressed & 0x48) == 0 {
                        ov.held_triggers.clear();
                        if let Some(&uid) = ov.order.get(ov.selected) {
                            st.pending_overlay_action = Some(OverlayAction::Commit(uid));
                        } else {
                            st.pending_overlay_action = Some(OverlayAction::Cancel);
                        }
                    }
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(kstate),
                ..
            } => {
                let pressed = matches!(kstate, wl_keyboard::KeyState::Pressed);
                if key == 42 || key == 54 {
                    st.shift_down = pressed;
                }
                let Some(ref mut ov) = st.overlay else {
                    return;
                };
                if pressed {
                    ov.fast_tap_deadline = None;
                    if TRIGGER_KEYS.contains(&key) {
                        ov.held_triggers.insert(key);
                        return;
                    }
                    let n = ov.order.len();
                    if n == 0 {
                        return;
                    }
                    let cols = ov.layout.cols as isize;
                    match key {
                        1 => {
                            // Escape
                            st.pending_overlay_action = Some(OverlayAction::Cancel);
                        }
                        28 | 57 => {
                            // Enter or Space
                            if let Some(&uid) = ov.order.get(ov.selected) {
                                st.pending_overlay_action = Some(OverlayAction::Commit(uid));
                            }
                        }
                        15 => {
                            // Tab
                            if ov.last_step_at.elapsed() >= Duration::from_millis(22) {
                                ov.last_step_at = Instant::now();
                                let delta = if st.shift_down { -1 } else { 1 };
                                ov.selected =
                                    (ov.selected as isize + delta).rem_euclid(n as isize) as usize;
                                st.needs_repaint = true;
                            }
                        }
                        106 | 38 => {
                            // Right / L
                            ov.selected = (ov.selected + 1) % n;
                            st.needs_repaint = true;
                        }
                        105 | 35 => {
                            // Left / H
                            ov.selected = (ov.selected + n - 1) % n;
                            st.needs_repaint = true;
                        }
                        108 | 36 => {
                            // Down / J
                            let next = ov.selected as isize + cols;
                            if (next as usize) < n {
                                ov.selected = next as usize;
                                st.needs_repaint = true;
                            }
                        }
                        103 | 37 => {
                            // Up / K
                            let prev = ov.selected as isize - cols;
                            if prev >= 0 {
                                ov.selected = prev as usize;
                                st.needs_repaint = true;
                            }
                        }
                        111 | 14 | 17 | 16 | 62 => {
                            // Delete (111), Backspace (14), W (17), Q (16), or F4 (62):
                            // Close highlighted window while keeping the Alt-Tab overlay open!
                            if let Some(&uid) = ov.order.get(ov.selected) {
                                st.request_close_window(uid);
                            }
                        }
                        _ => {}
                    }
                } else if TRIGGER_KEYS.contains(&key) {
                    ov.held_triggers.remove(&key);
                    if ov.held_triggers.is_empty() {
                        if let Some(&uid) = ov.order.get(ov.selected) {
                            st.pending_overlay_action = Some(OverlayAction::Commit(uid));
                        } else {
                            st.pending_overlay_action = Some(OverlayAction::Cancel);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for DaemonState {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(ref mut ov) = st.overlay else {
            return;
        };
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                ov.pointer_xy = (surface_x, surface_y);
                if ov.refresh_hover() {
                    st.needs_repaint = true;
                }
            }
            wl_pointer::Event::Leave { .. } => {
                ov.pointer_xy = (-1.0, -1.0);
                if ov.refresh_hover() {
                    st.needs_repaint = true;
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                ov.refresh_hover();
                if button == 0x110 {
                    // BTN_LEFT: click `×` close button to close window in-place, else click card to focus
                    if let Some(cidx) = ov.hovered_close {
                        if let Some(&uid) = ov.order.get(cidx) {
                            st.request_close_window(uid);
                        }
                    } else if let Some(idx) = ov.hovered {
                        if let Some(&uid) = ov.order.get(idx) {
                            st.pending_overlay_action = Some(OverlayAction::Commit(uid));
                        }
                    } else {
                        st.pending_overlay_action = Some(OverlayAction::Cancel);
                    }
                } else if button == 0x112 {
                    // BTN_MIDDLE: middle-click anywhere on a card closes that window in-place!
                    if let Some(idx) = ov.hovered {
                        if let Some(&uid) = ov.order.get(idx) {
                            st.request_close_window(uid);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for DaemonState {
    fn event(_: &mut Self, _: &zwlr_layer_shell_v1::ZwlrLayerShellV1, _: zwlr_layer_shell_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for DaemonState {
    fn event(
        st: &mut Self,
        ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                ls.ack_configure(serial);
                if let Some(ref mut ov) = st.overlay {
                    ov.configured = true;
                    st.needs_repaint = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                st.pending_overlay_action = Some(OverlayAction::Cancel);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1, ()>
    for DaemonState
{
    fn event(
        _: &mut Self,
        _: &zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        _: zwp_keyboard_shortcuts_inhibit_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ()>
    for DaemonState
{
    fn event(
        _: &mut Self,
        _: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        _: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, ()> for DaemonState {
    fn event(
        st: &mut Self,
        _: &ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            let uid = st.next_uid;
            st.next_uid += 1;
            let cosmic_handle = match (&st.cosmic_info, st.cosmic_info_ver >= 2) {
                (Some(info), true) => Some(info.get_cosmic_toplevel(&toplevel, qh, uid)),
                _ => None,
            };
            let created_at = if st.startup_discovery {
                Instant::now() - Duration::from_secs(10)
            } else {
                Instant::now()
            };
            st.windows.push(TrackedWindow {
                uid,
                ext_handle: toplevel,
                cosmic_handle,
                title: String::new(),
                app_id: String::new(),
                is_minimized: false,
                is_activated: false,
                closed: false,
                mru_seq: uid,
                raw_w: 0,
                raw_h: 0,
                created_at,
                pending_settle_capture: false,
                capture_backoff_until: None,
                thumb: None,
                last_thumb_at: None,
            });
        }
    }

    event_created_child!(
        DaemonState,
        ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        [
            ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()),
        ]
    );
}

impl Dispatch<ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()> for DaemonState {
    fn event(
        st: &mut Self,
        handle: &ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let mut trigger_cap = None;
        let mut closed_uid = None;
        if let Some(w) = st.windows.iter_mut().find(|w| &w.ext_handle == handle) {
            match event {
                ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                    w.title = title;
                    if st.overlay.is_some() {
                        st.needs_repaint = true;
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                    w.app_id = app_id;
                }
                ext_foreign_toplevel_handle_v1::Event::Done => {
                    if w.thumb.is_none() && !w.is_minimized && !w.closed && w.app_id != "cosmic-win-tab" {
                        if Self::is_capture_ready(w, XWAYLAND_SETTLE_DELAY) {
                            trigger_cap = Some(w.uid);
                        } else {
                            w.pending_settle_capture = true;
                        }
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::Closed => {
                    w.closed = true;
                    w.pending_settle_capture = false;
                    if let Some(ch) = w.cosmic_handle.take() {
                        ch.destroy();
                    }
                    handle.destroy();
                    closed_uid = Some(w.uid);
                }
                _ => {}
            }
        }
        if let Some(uid) = trigger_cap {
            st.enqueue_capture(uid, false);
            st.pump_captures(qh);
        }
        if let Some(cuid) = closed_uid {
            st.capture_queue.retain(|&u| u != cuid);
            let closed_now = Instant::now();
            for qs in &mut st.quarantined_sessions {
                if qs.win_uid == cuid && qs.closed_at.is_none() {
                    qs.closed_at = Some(closed_now);
                }
            }
            st.windows.retain(|w| w.uid != cuid);
            if let Some(ref mut ov) = st.overlay {
                ov.order.retain(|&u| u != cuid);
                if ov.order.is_empty() {
                    st.pending_overlay_action = Some(OverlayAction::Cancel);
                } else {
                    ov.selected = ov.selected.min(ov.order.len() - 1);
                    ov.layout = compute_layout(ov.order.len());
                    ov.layer_surface.set_size(ov.layout.surf_w, ov.layout.surf_h);
                    ov.refresh_hover();
                    st.needs_repaint = true;
                }
            }
        }
    }
}

impl Dispatch<zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1, ()> for DaemonState {
    fn event(
        _: &mut Self,
        _: &zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1,
        _: zcosmic_toplevel_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1, u64> for DaemonState {
    fn event(
        st: &mut Self,
        _: &zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1,
        event: zcosmic_toplevel_handle_v1::Event,
        uid: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let zcosmic_toplevel_handle_v1::Event::State { state } = event {
            let mut is_min = false;
            let mut is_act = false;
            for chunk in state.chunks_exact(4) {
                let code = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if code == 1 {
                    is_min = true;
                } else if code == 2 {
                    is_act = true;
                }
            }
            let mut cap_uid = None;
            st.mru_clock += 1;
            let now_seq = st.mru_clock;
            if let Some(w) = st.windows.iter_mut().find(|w| w.uid == *uid) {
                let became_active = is_act && !w.is_activated;
                w.is_minimized = is_min;
                w.is_activated = is_act;
                if is_act && st.overlay.is_none() {
                    w.mru_seq = now_seq;
                }
                if (became_active || (w.thumb.is_none() && !is_min))
                    && !is_min
                    && w.app_id != "cosmic-win-tab"
                {
                    if Self::is_capture_ready(w, XWAYLAND_SETTLE_DELAY) {
                        cap_uid = Some(w.uid);
                    } else {
                        w.pending_settle_capture = true;
                    }
                }
            }
            if let Some(u) = cap_uid {
                st.enqueue_capture(u, false);
                st.pump_captures(qh);
            }
        }
    }
}

impl Dispatch<zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1, ()> for DaemonState {
    fn event(_: &mut Self, _: &zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1, _: zcosmic_toplevel_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl
    Dispatch<
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        (),
    > for DaemonState
{
    fn event(
        _: &mut Self,
        _: &ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        _: ext_foreign_toplevel_image_capture_source_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_capture_source_v1::ExtImageCaptureSourceV1, u64> for DaemonState {
    fn event(_: &mut Self, _: &ext_image_capture_source_v1::ExtImageCaptureSourceV1, _: ext_image_capture_source_v1::Event, _: &u64, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, ()> for DaemonState {
    fn event(_: &mut Self, _: &ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, _: ext_image_copy_capture_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, u64>
    for DaemonState
{
    fn event(
        st: &mut Self,
        _: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        uid: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(ref mut job) = st.active_capture else {
            return;
        };
        if job.win_uid != *uid {
            return;
        }
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                job.session_accepted = true;
                job.buf_w = width;
                job.buf_h = height;
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(fmt),
            } => {
                job.session_accepted = true;
                job.shm_formats.push(fmt);
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                job.session_accepted = true;
                if job.frame.is_some() {
                    return;
                }
                if job.buf_w == 0 || job.buf_h == 0 {
                    if let Some(dead) = st.active_capture.take() {
                        st.finish_or_quarantine_job(dead);
                    }
                    st.pump_captures(qh);
                    return;
                }
                let Some(ref shm) = st.shm else {
                    return;
                };
                let preferred = [
                    wl_shm::Format::Abgr8888,
                    wl_shm::Format::Xbgr8888,
                    wl_shm::Format::Argb8888,
                    wl_shm::Format::Xrgb8888,
                ];
                let chosen = preferred
                    .into_iter()
                    .find(|f| job.shm_formats.contains(f))
                    .or_else(|| job.shm_formats.first().copied())
                    .unwrap_or(wl_shm::Format::Xrgb8888);
                job.is_bgra = matches!(chosen, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888);
                match ShmAlloc::create(shm, job.buf_w, job.buf_h, chosen, qh, 0) {
                    Ok(alloc) => {
                        let frame = job.session.create_frame(qh, *uid);
                        frame.attach_buffer(&alloc.buffer);
                        frame.damage_buffer(0, 0, job.buf_w as i32, job.buf_h as i32);
                        frame.capture();
                        job.shm_alloc = Some(alloc);
                        job.frame = Some(frame);
                    }
                    Err(_) => {
                        if let Some(dead) = st.active_capture.take() {
                            st.finish_or_quarantine_job(dead);
                        }
                        st.pump_captures(qh);
                    }
                }
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                if let Some(dead) = st.active_capture.take() {
                    st.finish_or_quarantine_job(dead);
                }
                st.pump_captures(qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, u64> for DaemonState {
    fn event(
        st: &mut Self,
        _: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        uid: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(ref mut job) = st.active_capture else {
            return;
        };
        if job.win_uid != *uid {
            return;
        }
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(tr),
            } => {
                job.y_invert = matches!(
                    tr,
                    wl_output::Transform::Flipped180 | wl_output::Transform::_180
                );
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                if let Some(done_job) = st.active_capture.take() {
                    if let Some(ref alloc) = done_job.shm_alloc {
                        let w = done_job.buf_w;
                        let h = done_job.buf_h;
                        let stride = (w as usize) * 4;
                        let raw = alloc.as_slice();
                        let mut rgba = vec![0u8; stride * (h as usize)];
                        for y in 0..(h as usize) {
                            let sy = if done_job.y_invert {
                                (h as usize) - 1 - y
                            } else {
                                y
                            };
                            let srow = &raw[sy * stride..(sy + 1) * stride];
                            let drow = &mut rgba[y * stride..(y + 1) * stride];
                            if done_job.is_bgra {
                                for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                                    d[0] = s[2];
                                    d[1] = s[1];
                                    d[2] = s[0];
                                    d[3] = 255;
                                }
                            } else {
                                for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                                    d[0] = s[0];
                                    d[1] = s[1];
                                    d[2] = s[2];
                                    d[3] = 255;
                                }
                            }
                        }
                        if let Some(thumb) =
                            scale_window_capture_to_thumb(&rgba, w, h, THUMB_W, THUMB_H)
                        {
                            if let Some(win) = st.windows.iter_mut().find(|w| w.uid == *uid) {
                                win.raw_w = w;
                                win.raw_h = h;
                                win.capture_backoff_until = None;
                                win.thumb = Some(thumb);
                                win.last_thumb_at = Some(Instant::now());
                            }
                            if st
                                .overlay
                                .as_ref()
                                .is_some_and(|ov| ov.order.contains(uid))
                            {
                                st.needs_repaint = true;
                            }
                        }
                    }
                    st.finish_or_quarantine_job(done_job);
                }
                st.pump_captures(qh);
            }
            ext_image_copy_capture_frame_v1::Event::Failed { .. } => {
                if let Some(dead) = st.active_capture.take() {
                    st.finish_or_quarantine_job(dead);
                }
                st.pump_captures(qh);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Daemon Event Loop + CLI Trigger + Diagnostic PNG Preview
// ---------------------------------------------------------------------------

fn connect_wayland_auto() -> Result<Connection> {
    if let Ok(c) = Connection::connect_to_env() {
        return Ok(c);
    }
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".to_string());
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("wayland-") && !s.ends_with(".lock"))
        })
        .collect();
    candidates.sort();
    for cand in candidates {
        if let Ok(stream) = UnixStream::connect(&cand) {
            if let Ok(conn) = Connection::from_socket(stream) {
                return Ok(conn);
            }
        }
    }
    Err(anyhow!("Could not find active Wayland compositor socket in {dir}"))
}

fn flush_wayland(eq: &EventQueue<DaemonState>) -> Result<()> {
    match eq.flush() {
        Ok(()) => Ok(()),
        Err(WaylandError::Io(ref e))
            if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted =>
        {
            Ok(())
        }
        Err(e) => Err(anyhow!("Wayland flush error (compositor disconnected): {e}")),
    }
}

struct SockFileGuard(PathBuf);
impl Drop for SockFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_daemon() -> Result<()> {
    let conn = connect_wayland_auto()?;

    let sock_path = socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let sock = UnixDatagram::bind(&sock_path)?;
    sock.set_nonblocking(true)?;
    let _sock_guard = SockFileGuard(sock_path);

    let mut eq: EventQueue<DaemonState> = conn.new_event_queue();
    let qh = eq.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let mut st = DaemonState::new();
    eq.roundtrip(&mut st)?;
    st.attach_missing_cosmic_handles(&qh);
    eq.roundtrip(&mut st)?;
    eq.roundtrip(&mut st)?;
    st.startup_discovery = false;
    st.pump_captures(&qh);
    flush_wayland(&eq)?;

    let sock_fd = sock.as_raw_fd();

    loop {
        eq.dispatch_pending(&mut st)?;
        if let Some(act) = st.pending_overlay_action.take() {
            st.close_overlay_and_apply(act);
        }
        if st.needs_repaint {
            st.paint_overlay(&qh);
        }
        flush_wayland(&eq)?;

        // Compute poll timeout (infinite -1 when completely idle -> 0.0% CPU!)
        let mut timeout_ms: i32 = -1;
        if let Some(ref ov) = st.overlay {
            if let Some(dl) = ov.fast_tap_deadline {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    let act = ov
                        .order
                        .get(ov.selected)
                        .copied()
                        .map(OverlayAction::Commit)
                        .unwrap_or(OverlayAction::Cancel);
                    st.close_overlay_and_apply(act);
                    flush_wayland(&eq)?;
                    continue;
                }
                timeout_ms = (rem.as_millis() as i32).max(1);
            } else if !ov.saw_keyboard_enter {
                let elapsed = ov.last_step_at.elapsed();
                if elapsed >= Duration::from_millis(850) {
                    let act = ov
                        .order
                        .get(ov.selected)
                        .copied()
                        .map(OverlayAction::Commit)
                        .unwrap_or(OverlayAction::Cancel);
                    st.close_overlay_and_apply(act);
                    flush_wayland(&eq)?;
                    continue;
                }
                let rem = Duration::from_millis(850).saturating_sub(elapsed);
                timeout_ms = (rem.as_millis() as i32).max(10);
            }
        }
        if st.active_capture.is_some() {
            timeout_ms = if timeout_ms < 0 {
                220
            } else {
                timeout_ms.min(220)
            };
        }
        if let Some(maint_ms) = st.next_maintenance_timeout_ms() {
            timeout_ms = if timeout_ms < 0 {
                maint_ms
            } else {
                timeout_ms.min(maint_ms)
            };
        }

        let guard: Option<ReadEventsGuard> = eq.prepare_read();
        let wl_fd = conn.as_fd().as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            drop(guard);
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(anyhow!("poll failed: {err}"));
        }

        if rc > 0 && (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            drop(guard);
            return Err(anyhow!(
                "Wayland compositor socket closed/reset (revents=0x{:x}); exiting for clean systemd reconnect",
                fds[0].revents
            ));
        }

        if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
            if let Some(g) = guard {
                match g.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(ref e))
                        if e.kind() == ErrorKind::WouldBlock
                            || e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => {
                        return Err(anyhow!("Wayland socket read failed: {e}"));
                    }
                }
            }
        } else {
            drop(guard);
        }

        if rc > 0 && (fds[1].revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 64];
            while let Ok(n) = sock.recv(&mut buf) {
                let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                match cmd {
                    "next" | "alt-tab" => st.open_or_step(1, &qh),
                    "prev" | "shift-alt-tab" => st.open_or_step(-1, &qh),
                    "cancel" | "close" => {
                        st.close_overlay_and_apply(OverlayAction::Cancel);
                    }
                    "close-selected" | "kill-selected" => {
                        if let Some(uid) = st.overlay.as_ref().and_then(|ov| ov.order.get(ov.selected).copied()) {
                            st.request_close_window(uid);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Check fast-tap auto-commit or capture timeout
        if let Some(ref ov) = st.overlay {
            if let Some(dl) = ov.fast_tap_deadline {
                if Instant::now() >= dl {
                    let act = ov
                        .order
                        .get(ov.selected)
                        .copied()
                        .map(OverlayAction::Commit)
                        .unwrap_or(OverlayAction::Cancel);
                    st.close_overlay_and_apply(act);
                }
            }
        }
        st.pump_captures(&qh);
        if st.needs_repaint {
            st.paint_overlay(&qh);
        }
        flush_wayland(&eq)?;
    }
}

fn send_command(cmd: &str) -> Result<()> {
    let sp = socket_path();
    let client = UnixDatagram::unbound()?;
    if client.send_to(cmd.as_bytes(), &sp).is_ok() {
        return Ok(());
    }

    // Auto-spawn daemon if not running yet
    let exe = std::env::current_exe()?;
    let _ = std::process::Command::new(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(600) {
        std::thread::sleep(Duration::from_millis(20));
        if client.send_to(cmd.as_bytes(), &sp).is_ok() {
            return Ok(());
        }
    }
    Err(anyhow!("Timed out connecting to cosmic-win-tab daemon at {}", sp.display()))
}

fn run_preview_png(out_png: &Path) -> Result<()> {
    let conn = connect_wayland_auto()?;
    let mut eq: EventQueue<DaemonState> = conn.new_event_queue();
    let qh = eq.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let mut st = DaemonState::new();
    eq.roundtrip(&mut st)?;
    st.attach_missing_cosmic_handles(&qh);
    eq.roundtrip(&mut st)?;
    eq.roundtrip(&mut st)?;
    st.startup_discovery = false;

    let order = st.sorted_switcher_windows();
    println!("Discovered {} open toplevel windows:", order.len());
    for &uid in &order {
        st.enqueue_capture(uid, false);
    }
    st.pump_captures(&qh);
    let _ = eq.flush();

    let t0 = Instant::now();
    while (st.active_capture.is_some() || !st.capture_queue.is_empty())
        && t0.elapsed() < Duration::from_millis(1200)
    {
        let _ = eq.flush();
        if let Some(g) = eq.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: conn.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
            if rc > 0 {
                let _ = g.read();
            } else {
                drop(g);
            }
        }
        eq.dispatch_pending(&mut st)?;
        st.pump_captures(&qh);
    }

    for (i, &uid) in order.iter().enumerate() {
        if let Some(w) = st.windows.iter().find(|w| w.uid == uid) {
            println!(
                "  [{}] app_id={:?} title={:?} active={} min={} thumb={}",
                i,
                w.app_id,
                w.title,
                w.is_activated,
                w.is_minimized,
                w.thumb
                    .as_ref()
                    .map(|t| format!("{}x{}", t.w, t.h))
                    .unwrap_or_else(|| "none".into())
            );
        }
    }

    let layout = compute_layout(order.len());
    let selected = if order.len() > 1 { 1 } else { 0 };

    let mut small_icons = Vec::new();
    let mut big_icons = Vec::new();
    let mut app_names = Vec::new();
    for &uid in &order {
        if let Some(w) = st.windows.iter().find(|w| w.uid == uid) {
            small_icons.push(st.icons.get_icon(&w.app_id, &w.title, 24));
            big_icons.push(st.icons.get_icon(&w.app_id, &w.title, 64));
            let aname = st
                .icons
                .pretty_app_name(&w.app_id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| friendly_app_name(&w.app_id));
            app_names.push(aname);
        }
    }

    let mut card_views = Vec::new();
    for (i, &uid) in order.iter().enumerate() {
        if let Some(w) = st.windows.iter().find(|w| w.uid == uid) {
            card_views.push(CardView {
                title: &w.title,
                app_name: &app_names[i],
                is_minimized: w.is_minimized,
                icon: &small_icons[i],
                thumb: w.thumb.as_ref(),
                big_icon: &big_icons[i],
            });
        }
    }

    let mut buf = vec![0u8; (layout.surf_w * layout.surf_h * 4) as usize];
    render_hud_premul_bgra(
        &mut buf,
        &layout,
        &card_views,
        selected,
        Some(0),
        Some(0),
        st.font.as_ref(),
    );
    let img = premul_bgra_to_rgba_png(&buf, layout.surf_w, layout.surf_h);
    img.save(out_png)?;
    println!(
        "Saved HUD preview ({}x{}) -> {}",
        layout.surf_w,
        layout.surf_h,
        out_png.display()
    );
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("daemon") => run_daemon(),
        Some("prev") | Some("shift-alt-tab") => send_command("prev"),
        Some("cancel") | Some("close") => send_command("cancel"),
        Some("close-selected") | Some("kill-selected") => send_command("close-selected"),
        Some("preview") => {
            let out = args
                .next()
                .unwrap_or_else(|| "/tmp/cosmic_win_tab_preview.png".to_string());
            run_preview_png(Path::new(&out))
        }
        Some("next") | Some("alt-tab") | None => send_command("next"),
        Some(other) => Err(anyhow!(
            "Usage: cosmic-win-tab [daemon | next | prev | cancel | preview <out.png>] (got {other})"
        )),
    }
}
