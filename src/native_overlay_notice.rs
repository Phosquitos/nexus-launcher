//! Short notifications never take keyboard focus. Only a verified game offer accepts pointer input.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

// Small notices keep their familiar card; Pulse B1 needs room for the header.
pub(super) const NOTICE_HEIGHT: u32 = 100;
pub(super) const NOTICE_WIDTH: u32 = 380;
pub(super) const NOTICE_MARGIN: u32 = 8;
pub(super) const PULSE_WIDTH: u32 = 420;
// The 142 px card (4 px transparent border included) travels inside a 165 px
// viewport that abuts the monitor bottom edge. At rest the card top sits at
// 4 px, leaving the 19 px internal gap below it. At the start of the slide the
// card top is 173 px, beyond the 165 px viewport, so no pixel of it is visible.
// The viewport itself never moves.
pub(super) const PULSE_HEIGHT: u32 = 165;
pub(super) const PULSE_CARD: f64 = 142.;
pub(super) const PULSE_GAP: f64 = 19.;
pub(super) const PULSE_OFFSET: f64 = 4.;
pub(super) const PULSE_TRAVEL: f64 = 169.;
pub(super) const PULSE_REST_TOP: f64 = PULSE_OFFSET + PULSE_TRAVEL;
const LIFETIME: Duration = Duration::from_secs(5);
const MAP_LIMIT: Duration = Duration::from_secs(2);
// Pulse B1 travels 320 ms up from entirely below the resting place, rests,
// then slides back down in about 280 ms: 4560 ms in total.
pub(super) const SLIDE_IN: Duration = Duration::from_millis(320);
pub(super) const SLIDE_OUT: Duration = Duration::from_millis(280);
pub(super) const REST: Duration = Duration::from_millis(3960);
// Animations are sampled at a fixed 30 Hz so a slow or idle compositor can
// never stretch the choreography.
const FRAME: Duration = Duration::from_millis(33);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    Message,
    Invitation,
    Achievement { score: Option<u16>, header: String },
}
impl NoticeKind {
    // Only an achievement card travels with Pulse B1. Message/Invitation
    // keep their static card and use the shared notification cue.
    fn pulse(&self) -> Option<(Option<u16>, &str)> {
        match self {
            Self::Achievement { score, header } => Some((*score, header)),
            Self::Message | Self::Invitation => None,
        }
    }

    pub(super) fn cue(&self) -> Cue {
        match self {
            Self::Achievement { .. } => Cue::Achievement,
            Self::Message | Self::Invitation => Cue::Notification,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cue {
    Achievement,
    Notification,
}

#[allow(dead_code)]
enum CuePlayback {
    Achievement(super::achievement_audio::Playback),
    Notification(super::notification_audio::Playback),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub kind: NoticeKind,
    pub title: String,
    pub body: String,
    pub avatar: Option<AvatarPixels>,
}

#[derive(Default)]
pub(super) struct NoticeControl {
    pub(super) interactive: bool,
    clicked: AtomicBool,
    stopped: AtomicBool,
    shown: AtomicBool,
    audio: AtomicBool,
}
impl NoticeControl {
    pub(super) fn click(&self) {
        if self.interactive && self.presented() && !self.stopped() {
            self.clicked.store(true, Ordering::Release);
        }
    }
    pub(super) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub(super) fn shown(&self) {
        self.shown.store(true, Ordering::Release);
    }
    pub(super) fn presented(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }
    // Only the first drawn visible frame may start the cue, exactly once, and
    // never after the notice was dismissed.
    pub(super) fn claim_audio(&self) -> bool {
        !self.stopped()
            && self.shown.load(Ordering::Acquire)
            && self
                .audio
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}
pub(crate) struct NoticeWorker {
    control: Arc<NoticeControl>,
    task: Option<JoinHandle<std::result::Result<(), String>>>,
}
impl NoticeWorker {
    #[cfg(test)]
    pub(crate) fn start(
        row: Notice,
        backend: DisplayCapability,
        process: Option<GuideProcess>,
    ) -> io::Result<Self> {
        Self::start_card(row, backend, process, false)
    }
    pub(crate) fn clicked(&self) -> bool {
        !self.control.stopped() && self.control.clicked.load(Ordering::Acquire)
    }
    pub(crate) fn start_card(row: Notice, backend: DisplayCapability, process: Option<GuideProcess>, enabled: bool) -> io::Result<Self> {
        let control = Arc::new(NoticeControl {
            interactive: enabled && row.kind == NoticeKind::Invitation,
            ..Default::default()
        });
        let owned = control.clone();
        let task = thread::Builder::new()
            .name("nexus-game-notice".into())
            .spawn(move || {
                match backend {
                    DisplayCapability::Ready => run_wayland(&owned, &row, process),
                    DisplayCapability::X11Ready => x11::run_notice(&owned, &row, process),
                    _ => Err("No supported display for game notifications".into()),
                }
                .map_err(|error| error.to_string())
            })?;
        Ok(Self {
            control,
            task: Some(task),
        })
    }
    pub(crate) fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
    pub(crate) fn presented(&self) -> bool {
        self.control.presented()
    }
    pub(crate) fn stop(&self) {
        self.control.stopped.store(true, Ordering::Release);
    }
    pub(crate) fn reap(mut self) -> std::result::Result<(), String> {
        self.task
            .take()
            .unwrap()
            .join()
            .map_err(|_| "Game notification worker stopped unexpectedly".to_owned())?
    }
}
impl Drop for NoticeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

// Union of conservative rectangles inside the rounded 4px inset, shared by both hosts.
pub(super) fn card_region((w,h):(u32,u32)) -> impl Iterator<Item=(i32,i32,i32,i32)> {
    [(14,4),(7,7),(4,14)].into_iter().filter_map(move |(x,y)| {
        (w > 28 && h > 28).then(|| (x,y,w as i32-2*x,h as i32-2*y))
    })
}
#[derive(Default)]
pub(super) struct CardPointer {
    pub(super) size: Option<(u32,u32)>,
    position: Option<(f64,f64)>,
    press: Option<(f64,f64)>,
    held: bool,
    released: bool,
    draining: Option<Instant>,
}
impl CardPointer {
    pub(super) fn wayland_button(&mut self, button:u32, state:WEnum<wl_pointer::ButtonState>) {
        if button == 0x110 {
            match state {
                WEnum::Value(wl_pointer::ButtonState::Pressed) => self.button(true),
                WEnum::Value(wl_pointer::ButtonState::Released) => self.button(false),
                _ => self.leave(),
            }
        }
    }
    pub(super) fn motion(&mut self, x:f64, y:f64) {
        let inside = self.size.is_some_and(|s|card_region(s).any(|(l,t,w,h)|
            (l as f64..(l+w) as f64).contains(&x) && (t as f64..(t+h) as f64).contains(&y)));
        if !inside || self.press.is_some_and(|(a,b)| (x-a).abs().max((y-b).abs()) > 8.) { self.press=None; }
        self.position=inside.then_some((x,y));
    }
    pub(super) fn leave(&mut self) { self.position=None; self.press=None; }
    pub(super) fn button(&mut self, down:bool) {
        if down {
            self.press=if self.held {None} else {self.position};
        } else {
            self.released |= self.held && self.press.take().is_some() && self.position.is_some();
        }
        self.held=down;
    }
    // Let the compositor finish its implicit button sequence. Never route a late release.
    pub(super) fn done(&mut self, control:&NoticeControl, expired:bool) -> bool {
        if expired || control.stopped() || self.draining.is_some() {
            self.leave();
            return !self.held || self.draining.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2);
        }
        if self.released { control.click(); return true; }
        false
    }
}

slint::slint! {
    export component NoticeView inherits Window {
        background: transparent;
        in property <bool> invitation;
        in property <string> notice-title;
        in property <string> body;
        in property <image> picture;
        in property <bool> picture-loaded;
        in property <string> initials;
        Rectangle {
            x: 4px; y: 4px; width: parent.width - 8px; height: parent.height - 8px;
            // Same Xbox green family as the Pulse card: #107c10 body, darker
            // #0c620c accents, white text, accessible on every stop.
            background: #107c10; border-width: 1px; border-color: #59d962; border-radius: 10px;
            Rectangle {
                x: 13px; y: 17px; width: 52px; height: 52px; border-radius: 26px; clip: true;
                background: #0c620c; border-width: 1px; border-color: #9fd8a2;
                if root.picture-loaded: Image { x: 0px; y: 0px; width: parent.width; height: parent.height; source: root.picture; image-fit: cover; }
                if !root.picture-loaded && root.invitation: Image {
                    x: 9px; y: 9px; width: 34px; height: 34px;
                    source: @image-url("../assets/icons/circle-user-round.svg"); colorize: #ffffff;
                }
                if !root.picture-loaded && !root.invitation: Text { text: root.initials; color: #ffffff; font-size: 19px; font-weight: 650;
                       horizontal-alignment: center; vertical-alignment: center; }
            }
            Text { x: 78px; y: 10px; width: parent.width - 91px; height: 24px;
                   text: root.notice-title; font-size: 17px; font-weight: 700; color: #ffffff; overflow: elide; }
            Text { x: 78px; y: 38px; width: parent.width - 91px; height: 48px;
                   text: root.body; font-size: 15px; color: #ffffff; wrap: word-wrap; overflow: elide; }
        }
    }
}

slint::slint! {
    // Pulse B1 card. The layer surface is a fixed, clipped, transparent
    // viewport; only the card and its contents travel inside it, so the slide
    // never depends on negative compositor margins.
    export component PulseView inherits Window {
        background: transparent;
        // 0 = whole card below the visible edge, 1 = resting place.
        in property <float> lift;
        in property <string> header;
        in property <string> achievement-title;
        in property <string> description;
        in property <string> score;
        in property <bool> score-shown;
        in property <image> picture;
        in property <bool> picture-loaded;
        in property <string> initials;
        Rectangle {
            x: 4px; y: 4px + (1 - root.lift) * 169px;
            width: parent.width - 8px; height: 142px; clip: true;
            background: #107c10; border-width: 1px; border-color: #59d962; border-radius: 12px;
            Rectangle {
                x: 1px; y: 1px; width: parent.width - 2px; height: 35px;
                background: #0c620c; border-radius: 11px;
                // Header text shares the art column so it sits over the title.
                Text { x: 124px; y: 0px; width: parent.width - 138px; height: 35px;
                       text: root.header; color: #ffffff; font-size: 13px; font-weight: 800;
                       vertical-alignment: center; overflow: elide; }
            }
            // Artwork overlaps the header border, as in the approved B1 layout.
            Rectangle {
                x: 16px; y: 22px; width: 96px; height: 96px; border-radius: 9px; clip: true;
                background: #0c620c; border-width: 1px; border-color: #9fd8a2;
                if root.picture-loaded: Image { x: 0px; y: 0px; width: parent.width; height: parent.height; source: root.picture; image-fit: cover; }
                if !root.picture-loaded: Text { text: root.initials; color: #ffffff; font-size: 34px; font-weight: 750;
                       horizontal-alignment: center; vertical-alignment: center; }
            }
            Text { x: 128px; y: 44px; width: parent.width - 190px; height: 30px;
                   text: root.achievement-title; color: #ffffff; font-size: 24px; font-weight: 750;
                   vertical-alignment: center; overflow: elide; }
            Rectangle {
                x: parent.width - 70px; y: 48px; width: 54px; height: 22px; border-radius: 11px;
                visible: root.score-shown; background: #075308;
                Text { x: 0px; y: 0px; width: parent.width; height: parent.height; text: root.score;
                       color: #ffffff; font-size: 14px; font-weight: 750;
                       horizontal-alignment: center; vertical-alignment: center; }
            }
            Text { x: 128px; y: 78px; width: parent.width - 146px; height: 56px;
                   text: root.description; color: #ffffff; font-size: 16px;
                   wrap: word-wrap; overflow: elide; }
        }
    }
}

fn software_window(size: (u32, u32)) -> Result<Rc<MinimalSoftwareWindow>> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SoftwarePlatform(window.clone())))?;
    window.set_size(PhysicalSize::new(size.0, size.1));
    Ok(window)
}

fn initials(title: &str) -> String {
    let initials = title
        .split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .take(2)
        .collect::<String>();
    if initials.is_empty() {
        "X".into()
    } else {
        initials
    }
}

pub(super) fn notice_scene(row: &Notice) -> Result<(Rc<MinimalSoftwareWindow>, NoticeView)> {
    let window = software_window((NOTICE_WIDTH, NOTICE_HEIGHT))?;
    let view = NoticeView::new()?;
    view.set_notice_title(row.title.as_str().into());
    view.set_body(row.body.as_str().into());
    view.set_invitation(row.kind == NoticeKind::Invitation);
    view.set_picture(row.avatar.as_ref().map(AvatarPixels::image).unwrap_or_default());
    view.set_picture_loaded(row.avatar.is_some());
    if row.kind != NoticeKind::Invitation {
        view.set_initials(initials(&row.title).into());
    }
    view.show()?;
    Ok((window, view))
}

// Gamerscore is not localized by the Xbox client either.
pub(super) fn achievement_score(score: u16) -> String {
    format!("+{score} G")
}

pub(super) fn achievement_scene(
    row: &Notice,
    score: Option<u16>,
    header: &str,
) -> Result<(Rc<MinimalSoftwareWindow>, PulseView)> {
    let window = software_window((PULSE_WIDTH, PULSE_HEIGHT))?;
    let view = PulseView::new()?;
    view.set_header(header.into());
    view.set_achievement_title(row.title.as_str().into());
    view.set_description(row.body.as_str().into());
    view.set_picture(row.avatar.as_ref().map(AvatarPixels::image).unwrap_or_default());
    view.set_picture_loaded(row.avatar.is_some());
    // No trophy artwork is invented: a missing cover shows a neutral monogram.
    view.set_initials(initials(&row.title).into());
    view.set_score(score.map(achievement_score).unwrap_or_default().into());
    view.set_score_shown(score.is_some());
    view.set_lift(0.);
    view.show()?;
    Ok((window, view))
}

// Top edge of the 142 px card inside the 183 px viewport. 4 px at rest and
// 172 px when the whole card plus the 23 px gap sits below the visible edge.
pub(super) fn pulse_card_top(lift: f32) -> f64 {
    PULSE_OFFSET + PULSE_TRAVEL * f64::from(1. - lift)
}

// 0 while the card is entirely below its resting place, 1 when it rests.
// Both ends are accelerated, matching the cubic-bezier preview.
pub(super) fn slide_lift(elapsed: Duration) -> f32 {
    if elapsed >= SLIDE_IN + REST + SLIDE_OUT {
        return 0.;
    }
    if elapsed < SLIDE_IN {
        let t = elapsed.as_secs_f32() / SLIDE_IN.as_secs_f32();
        return t * t * (0.62 + 0.38 * t);
    }
    if elapsed < SLIDE_IN + REST {
        return 1.;
    }
    let t = ((elapsed - SLIDE_IN - REST).as_secs_f32() / SLIDE_OUT.as_secs_f32()).clamp(0., 1.);
    (1. - t) * (1. - t) * (1. + 0.62 * t)
}

pub(super) fn notice_deadline() -> Instant {
    Instant::now() + LIFETIME
}

fn run_wayland(control: &NoticeControl, row: &Notice, process: Option<GuideProcess>) -> Result<()> {
    use zwlr_layer_surface_v1::Anchor;
    // Select the owned game monitor before building any scene so the first
    // frame can appear as soon as the compositor maps the surface.
    let mut registry = display::Registry::current()?;
    let mut queue = registry.queue::<Host>();
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = registry.bind(&qh, 4)?;
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = registry.bind(&qh, 4)?;
    let shm: wl_shm::WlShm = registry.bind(&qh, 1)?;
    let selected = wayland_output(&mut registry, process)?;
    if control.stopped() {
        return Ok(());
    }
    let launch = match row.kind.pulse() {
        Some((score, header)) => {
            let (window, view) = achievement_scene(row, score, header)?;
            let monitor = registry.bounds(selected.as_ref().map(|(id, _)| *id));
            Launch {
                window,
                view: SlideView::Pulse(view),
                // Leave both horizontal edges unanchored. KWin starts a
                // fixed-width surface pinned to both edges at the left edge.
                width: monitor.map_or(PULSE_WIDTH, |(w, _)| PULSE_WIDTH.min(w.max(1))),
                height: monitor.map_or(PULSE_HEIGHT, |(_, h)| PULSE_HEIGHT.min(h.max(1))),
                role: "nexus-achievement-notification",
                anchor: Anchor::Bottom,
                // The viewport abuts the monitor bottom; the gap is internal.
                margin: (0, 0, 0, 0),
                achievement: true,
                cue: row.kind.cue(),
            }
        }
        None => {
            let (window, view) = notice_scene(row)?;
            Launch {
                window,
                view: SlideView::Card(view),
                width: NOTICE_WIDTH,
                height: NOTICE_HEIGHT,
                role: "nexus-game-notification",
                anchor: Anchor::Bottom | Anchor::Right,
                margin: (0, NOTICE_MARGIN as i32, NOTICE_MARGIN as i32, 0),
                achievement: false,
                cue: row.kind.cue(),
            }
        }
    };
    present(
        control,
        &mut registry,
        &mut queue,
        &compositor,
        &shell,
        &shm,
        selected,
        launch,
    )
}

struct Launch {
    window: Rc<MinimalSoftwareWindow>,
    view: SlideView,
    width: u32,
    height: u32,
    role: &'static str,
    anchor: zwlr_layer_surface_v1::Anchor,
    margin: (i32, i32, i32, i32),
    achievement: bool,
    cue: Cue,
}

#[allow(clippy::too_many_arguments)]
fn present(
    control: &NoticeControl,
    registry: &mut display::Registry,
    queue: &mut EventQueue<Host>,
    compositor: &wl_compositor::WlCompositor,
    shell: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
    shm: &wl_shm::WlShm,
    selected: Option<(u32, wayland_client::protocol::wl_output::WlOutput)>,
    launch: Launch,
) -> Result<()> {
    use zwlr_layer_surface_v1::KeyboardInteractivity;
    let Launch {
        window,
        view,
        width,
        height,
        role: name,
        anchor,
        margin,
        achievement,
        cue,
    } = launch;
    let qh = queue.handle();
    let _seat:Option<wl_seat::WlSeat> = if control.interactive {registry.bind(&qh,5).ok()} else {None};
    let surface = compositor.create_surface(&qh, ());
    let role = shell.get_layer_surface(
        &surface,
        selected.as_ref().map(|(_, output)| output),
        zwlr_layer_shell_v1::Layer::Overlay,
        name.into(),
        &qh,
        (),
    );
    role.set_size(width, height);
    role.set_anchor(anchor);
    role.set_margin(margin.0, margin.1, margin.2, margin.3);
    role.set_exclusive_zone(-1);
    role.set_keyboard_interactivity(KeyboardInteractivity::None);
    let region = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&region));
    region.destroy();
    surface.commit();
    let mut host = Host {
        layer: Some(Layer {
            surface,
            role,
            size: None,
            requested_width: width,
            requested_height: height,
            buffers: Vec::new(),
            resized: false,
            frame_pending: false,
            frames: 0,
        }),
        window,
        pointer: None,
        pointer_position: None,
        enter_serial:None, controller:false,
        drag_anchor: None,
        drag_delta: None,
        movable: false,
        keyboard: None,
        keymap: None,
        keyboard_focused: false,
        wants_keyboard: false,
        notice_pointer: Some(CardPointer::default()),
        cursor: if control.interactive {arrow_cursor(shm,compositor,&qh).ok()} else {None},
        closed: false,
        dismiss: false,
        keyboard_entered: false,
        escape_close: None,
        left_pressed: false,
    };
    let map_deadline = Instant::now() + MAP_LIMIT;
    let mut start: Option<Instant> = None;
    let mut visible_frame = None;
    let mut presented = false;
    let mut _audio: Option<CuePlayback> = None;
    while !host.closed {
        registry.dispatch_pending()?;
        if selected
            .as_ref()
            .is_some_and(|(id, _)| !registry.has_output(*id))
        {
            break;
        }
        let mapped = host.layer.as_ref().is_some_and(|layer| layer.frames > 0);
        let now = Instant::now();
        if !mapped && now >= map_deadline {
            return Err("Notification surface was not mapped".into());
        }
        if mapped && start.is_none() {
            start = Some(now);
        }
        let card = host.notice_pointer.as_mut().unwrap();
        if card.done(control, start.is_some_and(|s| now >= s + notice_window(achievement))) { break; }
        if let Some(layer) = host.layer.as_ref() {
            let size = layer.size.filter(|_| presented && control.interactive && host.pointer.is_some());
            if card.size != size {
                card.leave();
                card.size = size;
                let region = compositor.create_region(&qh, ());
                for (x,y,w,h) in size.into_iter().flat_map(card_region) { region.add(x,y,w,h); }
                layer.surface.set_input_region(Some(&region));
                region.destroy();
                layer.surface.commit();
            }
        }
        slint::platform::update_timers_and_animations();
        let lift=start.filter(|_|achievement).map_or(0.,|start|slide_lift(now.saturating_duration_since(start)));
        view.set_lift(lift);
        if draw_notice(&mut host, shm, &qh)? && visible_frame.is_none() {
            if let Some(layer)=host.layer.as_ref() {
                if !achievement || layer.size.is_some_and(|(_,h)|pulse_card_top(lift).ceil()<f64::from(h)) {
                    visible_frame=Some(layer.frames.saturating_add(1));
                }
            }
        }
        dispatch(queue, &mut host)?;
        // The clear frame maps the surface and starts animation, but only the
        // first acknowledged frame containing the card can start the cue.
        if !presented && visible_frame.is_some_and(|frame|host.layer.as_ref().is_some_and(|layer|layer.frames>=frame)) {
            if control.stopped() {break;}
            presented=true;
            control.shown();
            if control.claim_audio() {
                _audio = match cue {
                    Cue::Achievement => super::achievement_audio::play().map(CuePlayback::Achievement),
                    Cue::Notification => super::notification_audio::play().map(CuePlayback::Notification),
                };
            }
        }
    }
    drop(host.layer.take());
    queue.flush()?;
    view.hide()?;
    Ok(())
}

// Message and Invitation keep their established lifetime. Pulse B1 is short.
pub(super) fn notice_window(achievement: bool) -> Duration {
    if achievement {
        SLIDE_IN + REST + SLIDE_OUT
    } else {
        LIFETIME
    }
}

// Renders the static viewport for one shm frame. Card contents are drawn by
// Slint itself, so the only per-frame work here is the shm attachment.
fn draw_notice(
    host: &mut Host,
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<Host>,
) -> Result<bool> {
    let Some(layer) = host
        .layer
        .as_mut()
        .filter(|layer| !layer.frame_pending && layer.buffers.len() < 2)
    else {
        return Ok(false);
    };
    let Some((width, height)) = layer.size else {
        return Ok(false);
    };
    let (pixels_len, stride) = layout(width, height)?;
    if layer.resized {
        host.window.set_size(PhysicalSize::new(width, height));
        host.window.window().request_redraw();
        layer.resized = false;
    }
    let mut data = None;
    host.window.draw_if_needed(|renderer| {
        let mut pixels = vec![PremultipliedRgbaColor::default(); pixels_len];
        renderer.render(&mut pixels, width as usize);
        data = Some(pixels);
    });
    let Some(pixels) = data else { return Ok(false) };
    let bytes: Vec<_> = pixels.iter().flat_map(|pixel| argb(*pixel)).collect();
    let mut fd = File::from(memfd_create(c"nexus-notification", MemFdCreateFlag::MFD_CLOEXEC)?);
    fd.write_all(&bytes)?;
    let pool = shm.create_pool(fd.as_fd(), bytes.len() as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    layer.surface.attach(Some(&buffer), 0, 0);
    layer.surface.damage(0, 0, width as i32, height as i32);
    layer.surface.frame(qh, layer.surface.clone());
    layer.surface.commit();
    layer.buffers.push(buffer);
    layer.frame_pending = true;
    Ok(true)
}

// The two passive scenes share one presentation path. Only the Pulse card
// travels; the Message/Invitation card is static.
pub(super) enum SlideView {
    Card(NoticeView),
    Pulse(PulseView),
}
impl SlideView {
    // 0 = entirely below the visible edge, 1 = resting place.
    pub(super) fn set_lift(&self, lift: f32) {
        if let Self::Pulse(view) = self {
            view.set_lift(lift);
        }
    }
    pub(super) fn hide(self) -> Result<()> {
        match self {
            Self::Card(view) => {
                view.hide()?;
                Ok(())
            }
            Self::Pulse(view) => {
                view.hide()?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_click_wayland_primary_inside_cancel_drag_timeout_and_stop() {
        use wl_pointer::ButtonState::{Pressed,Released};
        for case in ["valid","margin","corner","leave","drag","expired","stopped","other","no-press","passive","hidden"] {
            let control=NoticeControl{interactive:case!="passive",..Default::default()};
            if case!="hidden" {control.shown();}
            let mut card=CardPointer{size:Some((380,100)),..Default::default()};
            let (x,y)=match case {"margin"=>(378.,50.),"corner"=>(4.,4.),_=>(60.,60.)};
            card.motion(x,y);
            if case!="no-press" {card.wayland_button(if case=="other" {0x111}else{0x110},WEnum::Value(Pressed));}
            assert!(!card.done(&control,false));
            match case {
                "leave"=>card.leave(),"drag"=>card.motion(100.,50.),
                "expired"=>assert!(!card.done(&control,true)),
                "stopped"=>control.stopped.store(true,Ordering::Release), _=>{}
            }
            card.motion(60.,60.);
            card.wayland_button(0x110,WEnum::Value(Released));
            card.done(&control,false);
            assert_eq!(control.clicked.load(Ordering::Acquire),case=="valid","{case}");
        }
    }

    fn avatar() -> AvatarPixels {
        let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(2, 2);
        AvatarPixels::from_image(&slint::Image::from_rgba8(pixels)).unwrap()
    }
    fn row(kind: NoticeKind, avatar: Option<AvatarPixels>) -> Notice {
        Notice {
            kind,
            title: "Destiny".into(),
            body: "Complete the Game".into(),
            avatar,
        }
    }

    #[test]
    fn invitation_avatar_shows_sender() {
        let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(64, 64);
        for (i, p) in pixels.make_mut_slice().iter_mut().enumerate() {
            let (x, y) = (i % 64, i / 64);
            if (x as f32 - 31.5).hypot(y as f32 - 31.5) > 32. {
                continue;
            }
            *p = match y / 8 * 8 + x / 8 {
                18 | 21 | 33 | 38 | 42..=45 => slint::Rgba8Pixel::new(32, 24, 60, 255),
                _ => slint::Rgba8Pixel::new(255, 190, 60, 255),
            };
        }
        check_invitation(Some(
            AvatarPixels::from_image(&slint::Image::from_rgba8(pixels)).unwrap(),
        ));
    }

    #[test]
    fn invitation_avatar_missing_uses_player_icon_not_title_initials() {
        check_invitation(None);
    }

    fn check_invitation(avatar: Option<AvatarPixels>) {
        let loaded = avatar.is_some();
        let (window, view) = notice_scene(&Notice {
            kind: NoticeKind::Invitation,
            title: "Xbox Party".into(),
            body: "Nova invited you to a party.".into(),
            avatar,
        })
        .unwrap();
        window.set_size(PhysicalSize::new(NOTICE_WIDTH, NOTICE_HEIGHT));
        assert!(view.get_invitation() && view.get_initials().is_empty());
        assert_eq!(view.get_picture_loaded(), loaded);
        slint::platform::update_timers_and_animations();
        let shot = view.window().take_snapshot().unwrap();
        let image =
            image::RgbaImage::from_raw(shot.width(), shot.height(), shot.as_bytes().to_vec())
                .unwrap();
        let center = image.get_pixel(43, 47);
        if loaded {
            assert!(center[0] > 200 && center[2] < 100);
        } else {
            assert!((31..55).any(|x| image.get_pixel(x, 43)[2] > 180));
        }
        if let Some(dir) = std::env::var_os("NEXUS_TEST_INVITE_CAPTURE") {
            image
                .save(std::path::Path::new(&dir).join(if loaded {
                    "avatar.png"
                } else {
                    "fallback.png"
                }))
                .unwrap();
        }
        view.hide().unwrap();
    }

    #[test]
    fn game_notice_scene_uses_avatar_and_plain_text() {
        let (window, view) = notice_scene(&Notice {
            kind: NoticeKind::Message,
            title: "Xbox Friend".into(),
            body: "Readable message".into(),
            avatar: Some(avatar()),
        })
        .unwrap();
        window.set_size(PhysicalSize::new(NOTICE_WIDTH, NOTICE_HEIGHT));
        assert!(view.get_picture_loaded());
        assert_eq!(view.get_picture().size().width, 2);
        assert_eq!(view.get_initials(), "XF");
        assert_eq!(view.get_body(), "Readable message");
        assert!(!view.get_invitation());
        view.hide().unwrap();
    }

    #[test]
    fn achievement_scene_shows_header_score_and_square_art() {
        let (window, view) = achievement_scene(
            &row(achievement_kind(Some(50), "en"), Some(avatar())),
            Some(50),
            "ACHIEVEMENT UNLOCKED",
        )
        .unwrap();
        window.set_size(PhysicalSize::new(PULSE_WIDTH, PULSE_HEIGHT));
        assert_eq!(view.get_header(), "ACHIEVEMENT UNLOCKED");
        assert_eq!(view.get_achievement_title(), "Destiny");
        assert_eq!(view.get_description(), "Complete the Game");
        assert!(view.get_score_shown());
        assert_eq!(view.get_score(), "+50 G");
        assert!(view.get_picture_loaded());
        assert_eq!(view.get_lift(), 0., "the initial Wayland/X11 frame is offscreen");
        view.hide().unwrap();
    }

    #[test]
    fn achievement_without_score_or_cover_stays_neutral() {
        let row = row(achievement_kind(None, "cs"), None);
        let (score, header) = row.kind.pulse().unwrap();
        let (_, view) = achievement_scene(&row, score, header).unwrap();
        assert_eq!(view.get_header(), "ODEMČENÝ ÚSPĚCH");
        assert!(!view.get_score_shown());
        assert_eq!(view.get_score(), "");
        assert!(!view.get_picture_loaded());
        assert_eq!(view.get_initials(), "D");
        view.hide().unwrap();
    }

    #[test]
    fn achievement_slide_starts_below_the_edge_and_rests_about_four_seconds() {
        assert_eq!(slide_lift(Duration::ZERO), 0.);
        let half_in = SLIDE_IN / 2;
        assert!((0.1..0.4).contains(&slide_lift(half_in)));
        assert!(slide_lift(SLIDE_IN + REST / 2) >= 0.999);
        assert!((0.1..0.9).contains(&slide_lift(SLIDE_IN + REST + SLIDE_OUT / 2)));
        // The full sequence is 320 + 3960 + 280 ms and ends below the edge.
        assert_eq!(notice_window(true), Duration::from_millis(4560));
        assert_eq!(slide_lift(notice_window(true)), 0.);
        // The scene offset is driven by the same curve: hidden at both ends.
        for at in [Duration::ZERO,notice_window(true)] {
            assert!(pulse_card_top(slide_lift(at)) >= PULSE_HEIGHT as f64);
        }
        assert_eq!(pulse_card_top(slide_lift(SLIDE_IN + REST / 2)), 4.);
        // Initial slide steps progressively expose the card; the final frame
        // is fully clipped again on both display backends.
        assert_eq!(pulse_card_top(0.), 173.);
        assert!(pulse_card_top(slide_lift(half_in)) < PULSE_HEIGHT as f64);
        assert_eq!(PULSE_CARD, 142.);
        assert_eq!(pulse_card_top(1.), 4.);
        assert_eq!(PULSE_HEIGHT as f64 - (PULSE_OFFSET + PULSE_CARD), PULSE_GAP);
    }

    #[test]
    fn pulse_hidden_state_paints_no_pixels_in_the_viewport() {
        // Render the real scene at both ends of the slide. Only one
        // software platform may be installed per process, so this test owns it.
        let (window, view) = achievement_scene(
            &row(achievement_kind(Some(10), "en"), None),
            Some(10),
            "ACHIEVEMENT UNLOCKED",
        )
        .unwrap();
        let size = (PULSE_WIDTH * PULSE_HEIGHT) as usize;
        let painted = |lift: f32| {
            view.set_lift(lift);
            window.window().request_redraw();
            slint::platform::update_timers_and_animations();
            let mut pixels =
                vec![slint::platform::software_renderer::PremultipliedRgbaColor::default(); size];
            window.draw_if_needed(|r| {
                r.render(&mut pixels, PULSE_WIDTH as usize);
            });
            pixels.iter().filter(|pixel| pixel.alpha > 0).count()
        };
        assert_eq!(painted(0.), 0, "the card starts entirely below the edge");
        assert!(painted(1.) > 0, "the resting card is visible");
        view.hide().unwrap();
    }

    #[test]
    fn message_and_invitation_keep_their_lifetime_and_use_notification_cue() {
        assert_eq!(notice_window(false), Duration::from_secs(5));
        assert_eq!(NoticeKind::Message.pulse(), None);
        assert_eq!(NoticeKind::Invitation.pulse(), None);
        assert_eq!(NoticeKind::Message.cue(), Cue::Notification);
        assert_eq!(NoticeKind::Invitation.cue(), Cue::Notification);
        assert_eq!(
            achievement_kind(Some(15), "cs").pulse(),
            Some((Some(15), "ODEMČENÝ ÚSPĚCH"))
        );
        assert_eq!(achievement_kind(Some(15), "cs").cue(), Cue::Achievement);
    }

    #[test]
    fn cue_is_claimed_once_and_only_after_the_card_is_visible() {
        for kind in [
            NoticeKind::Message,
            NoticeKind::Invitation,
            achievement_kind(Some(15), "cs"),
        ] {
            let control = NoticeControl::default();
            let mut sink = Vec::new();
            if control.claim_audio() {
                sink.push(kind.cue());
            }
            assert!(sink.is_empty(), "hidden frames never start a cue");
            assert_eq!(control.audio.load(Ordering::Acquire), false);
            control.shown();
            if control.claim_audio() {
                sink.push(kind.cue());
            }
            assert!(!control.claim_audio(), "the cue never restarts");
            assert_eq!(sink, vec![kind.cue()]);
            assert!(control.presented());
        }
    }

    #[test]
    fn stopped_notice_never_claims_its_cue() {
        let control = NoticeControl::default();
        control.shown();
        control.stopped.store(true, Ordering::Release);
        assert!(!control.claim_audio());
        assert_eq!(control.audio.load(Ordering::Acquire), false);
    }

    fn achievement_kind(score: Option<u16>, language: &str) -> NoticeKind {
        NoticeKind::Achievement {
            score,
            header: crate::i18n::t(language, "social.achievement_unlock_header", &[]),
        }
    }

    #[test]
    fn notice_kind_clone_keeps_the_localized_header_and_score() {
        let kind = achievement_kind(Some(20), "en");
        let copy = kind.clone();
        assert_eq!(kind, copy);
        assert_eq!(copy.pulse(), Some((Some(20), "ACHIEVEMENT UNLOCKED")));
    }
}
