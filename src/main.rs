#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

#[cfg_attr(feature = "simulate", allow(dead_code))]
mod ap_log;
mod defmt_log;
mod net_services;
#[cfg(feature = "ota")]
mod ota;
mod watchdog;

use defmt_rtt as _;
use panic_probe as _;

#[cfg(feature = "usb-log")]
use core::cell::Cell;
#[cfg(feature = "ota")]
use core::cell::RefCell;
use cyw43::Control;
use cyw43_pio::PioSpi;
use embassy_futures::select::{select3, Either3};
#[cfg(feature = "ota")]
use embassy_rp::flash::{Blocking, Flash};
use embassy_rp::{
    clocks::RoscRng,
    dma,
    gpio::{Level, Output},
    peripherals::PIO0,
    pio::Pio,
    watchdog::Watchdog,
};
#[cfg(feature = "ota")]
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
#[cfg(any(feature = "ota", feature = "usb-log"))]
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex,
    channel::{Channel, Receiver, Sender},
    mutex::Mutex,
    watch::Watch,
};
use embassy_time::{with_timeout, Duration, Instant, Timer};
#[cfg(feature = "usb-log")]
use embassy_usb_logger::ReceiverHandler;
use git_testament::git_testament_macros;
#[cfg(feature = "ota")]
use picoserve::routing::post_service;
use picoserve::{
    io::{Read, Write},
    make_static,
    request::{Path, Request},
    response::{
        sse::{EventSource, EventWriter},
        EventStream, IntoResponse, Json, ResponseWriter, StatusCode,
    },
    routing::{get, get_service, parse_path_segment, post, PathRouterService},
    AppBuilder, AppRouter, ResponseSent,
};
use portable_atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(not(feature = "simulate"))]
use scoreboard_ctrl::decode::start_stop_pulse_needed;
use scoreboard_ctrl::decode::{clock_is_running, resolve_pending_running, STOPPED_AFTER_MS};
#[cfg(not(feature = "simulate"))]
use scoreboard_ctrl::decode::{
    parse_clock_packet, write_hex, ClockFramer, Push, PACKET_LEN, PACKET_MIN_INDEX,
};

git_testament_macros!(fw);

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GIT_HASH: &str = fw_commit_hash!();
const GIT_DATE: &str = fw_commit_date!();
const GIT_SHORT: &str = if GIT_HASH.len() >= 7 {
    GIT_HASH.split_at(7).0
} else {
    GIT_HASH
};

#[cfg(feature = "usb-log")]
embassy_rp::bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => embassy_rp::pio::InterruptHandler<embassy_rp::peripherals::PIO0>;
    USBCTRL_IRQ => embassy_rp::usb::InterruptHandler<embassy_rp::peripherals::USB>;
    UART1_IRQ => embassy_rp::uart::InterruptHandler<embassy_rp::peripherals::UART1>;
    DMA_IRQ_0 => dma::InterruptHandler<embassy_rp::peripherals::DMA_CH0>,
        dma::InterruptHandler<embassy_rp::peripherals::DMA_CH1>,
        dma::InterruptHandler<embassy_rp::peripherals::DMA_CH2>;
});

#[cfg(not(feature = "usb-log"))]
embassy_rp::bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => embassy_rp::pio::InterruptHandler<embassy_rp::peripherals::PIO0>;
    UART1_IRQ => embassy_rp::uart::InterruptHandler<embassy_rp::peripherals::UART1>;
    DMA_IRQ_0 => dma::InterruptHandler<embassy_rp::peripherals::DMA_CH0>,
        dma::InterruptHandler<embassy_rp::peripherals::DMA_CH1>,
        dma::InterruptHandler<embassy_rp::peripherals::DMA_CH2>;
});

const WIFI_SSID: &str = "Scoreboard";
/// Simultaneous HTTP/TCP clients. CYW43439 AP itself is max 4 Wi-Fi STAs.
const WEB_TASK_POOL_SIZE: usize = 12;
/// Open `GET /api/events` streams. Each one holds a web task until the phone
/// drops or the 60 s receive timeout fires. Four matches the AP station cap
/// and leaves workers for control posts, captive probes, and OTA.
const MAX_EVENT_STREAMS: usize = 4;
const NET_SOCKETS: usize = WEB_TASK_POOL_SIZE + 5;
const PULSE_MS: u64 = 50;
/// Repeated min/sec pulses while setting the clock. Slower than button
/// pulses so the board registers every step of the train.
const SET_PULSE_ON_MS: u64 = 100;
const SET_PULSE_OFF_MS: u64 = 100;

/// High time and trailing low time of one GPIO pulse.
#[derive(Clone, Copy)]
struct PulseTiming {
    on_ms: u64,
    off_ms: u64,
}

/// Single button presses: start/stop, scores, reset, clear, aux, and the
/// stop pulse before a set.
const BUTTON_PULSE: PulseTiming = PulseTiming {
    on_ms: PULSE_MS,
    off_ms: PULSE_MS,
};
/// Min/sec pulses of a set-timer train (manual set and the presets).
const SET_PULSE: PulseTiming = PulseTiming {
    on_ms: SET_PULSE_ON_MS,
    off_ms: SET_PULSE_OFF_MS,
};
const PORTAL_URL: &str = "http://192.168.0.1/";
const UI_HTML: &str = include_str!("../index.html");
const APPLE_SUCCESS: &str = "<HTML><HEAD><TITLE>Success</TITLE></HEAD><BODY>Success</BODY></HTML>";

static SERVED_UI: AtomicBool = AtomicBool::new(false);
static LAST_UI_MS: AtomicU32 = AtomicU32::new(0);
static HTTP_LIVE: portable_atomic::AtomicU8 = portable_atomic::AtomicU8::new(0);
/// Open `/api/events` streams, for the sse: open/close lines.
static SSE_LIVE: portable_atomic::AtomicU8 = portable_atomic::AtomicU8::new(0);

/// After this, a new phone's Apple captive probe is 302'd again.
const UI_CAPTIVE_MS: u32 = 90_000;
const SCORE_MAX: u16 = 99;

type Cs = CriticalSectionRawMutex;

/// Wakes `/api/events` streams when the visible scoreboard changes.
/// `()` is enough: waiters read `ScoreboardState` themselves, so a burst of
/// UART frames collapses to the latest snapshot.
static EVENTS: Watch<Cs, (), MAX_EVENT_STREAMS> = Watch::new();

/// Fields the phone renders. Duplicate UART frames of the same MM:SS must not wake streams.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Visible {
    minutes: u8,
    seconds: u8,
    running: bool,
    home: u16,
    away: u16,
    led: bool,
}

#[derive(Clone, Copy)]
enum Command {
    StartStop,
    Start,
    Stop,
    HomeInc,
    HomeDec,
    AwayInc,
    AwayDec,
    ScoresZero,
    Reset,
    LedOn,
    LedOff,
    SetTimer { min: u8, sec: u8 },
    Aux,
}

struct Io {
    start: Output<'static>,
    home_inc: Output<'static>,
    home_dec: Output<'static>,
    away_inc: Output<'static>,
    away_dec: Output<'static>,
    reset: Output<'static>,
    min_inc: Output<'static>,
    min_dec: Output<'static>,
    sec_inc: Output<'static>,
    sec_dec: Output<'static>,
    clear: Output<'static>,
    aux: Output<'static>,
}

impl Io {
    /// Enable the pad pull-down on every pulse line (GP1–GP11, GP13).
    fn hold_pulldowns(&self) {
        for pin in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 13] {
            embassy_rp::pac::PADS_BANK0.gpio(pin).modify(|w| {
                w.set_pde(true);
                w.set_pue(false);
            });
        }
    }
}

#[derive(Clone, Copy)]
struct SharedControl(&'static Mutex<Cs, Control<'static>>);

const PERIOD_MIN: u8 = 7;
const PERIOD_SEC: u8 = 30;

#[derive(Clone, Copy)]
struct ScoreboardState {
    minutes: u8,
    seconds: u8,
    running: bool,
    /// Pico-origin only. SK2229R UART does not carry scores.
    home: u16,
    away: u16,
    led: bool,
    last_change: Option<Instant>,
    /// Desired `running` after a GP1 pulse, until UART agrees (or 2 s elapse).
    pending_running: Option<bool>,
    pending_at: Option<Instant>,
    /// Last snapshot pushed to event streams.
    announced: Visible,
}

impl Default for ScoreboardState {
    fn default() -> Self {
        Self {
            minutes: PERIOD_MIN,
            seconds: PERIOD_SEC,
            running: false,
            home: 0,
            away: 0,
            led: false,
            last_change: None,
            pending_running: None,
            pending_at: None,
            announced: Visible {
                minutes: PERIOD_MIN,
                seconds: PERIOD_SEC,
                running: false,
                home: 0,
                away: 0,
                led: false,
            },
        }
    }
}

impl ScoreboardState {
    fn set_clock(&mut self, minutes: u8, seconds: u8) {
        if self.minutes != minutes || self.seconds != seconds {
            self.last_change = Some(Instant::now());
        }
        self.minutes = minutes;
        self.seconds = seconds;
        self.refresh_running();
    }

    fn age_ms(&self) -> u32 {
        match self.last_change {
            Some(t) => t.elapsed().as_millis().min(u32::MAX as u64) as u32,
            None => u32::MAX,
        }
    }

    fn pending_age_ms(&self) -> u64 {
        match self.pending_at {
            Some(t) => t.elapsed().as_millis(),
            None => 0,
        }
    }

    fn visible(&self) -> Visible {
        Visible {
            minutes: self.minutes,
            seconds: self.seconds,
            running: self.running,
            home: self.home,
            away: self.away,
            led: self.led,
        }
    }

    fn refresh_running(&mut self) {
        self.running = clock_is_running(self.minutes, self.seconds, self.age_ms() as u64);
        self.pending_running =
            resolve_pending_running(self.pending_running, self.running, self.pending_age_ms());
        if self.pending_running.is_none() {
            self.pending_at = None;
        }
        self.publish();
    }

    /// Wake event streams when time, running, scores, or the LED changed.
    fn publish(&mut self) {
        let view = self.visible();
        if view != self.announced {
            self.announced = view;
            EVENTS.sender().send(());
        }
    }

    /// Pulse GP1 if the effective run state disagrees with `want` (`None` = toggle).
    /// Does not write UART `running`.
    #[cfg(not(feature = "simulate"))]
    fn start_stop_pulse_for(&mut self, want: Option<bool>) -> bool {
        self.refresh_running();
        let effective = self.pending_running.unwrap_or(self.running);
        let pulse_needed = start_stop_pulse_needed(effective, want);
        if pulse_needed {
            self.pending_running = Some(want.unwrap_or(!effective));
            self.pending_at = Some(Instant::now());
        }
        pulse_needed
    }
}

#[derive(Clone, Copy)]
struct SharedScoreboard(&'static Mutex<Cs, ScoreboardState>);

type SharedWatchdog = &'static Mutex<Cs, Watchdog>;

struct AppProps {
    cmd: Sender<'static, Cs, Command, 8>,
    scoreboard: SharedScoreboard,
    #[cfg(feature = "ota")]
    flash: ota::SharedFlash,
    #[cfg(feature = "ota")]
    watchdog: ota::SharedWatchdog,
}

struct MarkUi;

fn hdr<'a>(parts: &picoserve::request::RequestParts<'a>, name: &str) -> &'a str {
    parts
        .headers()
        .get(name)
        .and_then(|v| v.as_str().ok())
        .unwrap_or("-")
}

fn ua_tag(ua: &str) -> &str {
    if ua.contains("CaptiveNetworkSupport") {
        "CNA"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") || ua.contains("iPod") {
        "iOS"
    } else if ua.contains("Macintosh") {
        "macOS"
    } else if ua.len() > 28 {
        &ua[..28]
    } else {
        ua
    }
}

fn log_http(parts: &picoserve::request::RequestParts<'_>, action: &str) {
    let path = parts.path().encoded();
    if path.starts_with("/api/status") {
        return;
    }
    log::debug!(
        "http: {} {} host={} ua={} served={} -> {}",
        parts.method(),
        path,
        hdr(parts, "Host"),
        ua_tag(hdr(parts, "User-Agent")),
        SERVED_UI.load(Ordering::Relaxed) as u8,
        action
    );
}

impl picoserve::routing::RequestHandlerService for MarkUi {
    async fn call_request_handler_service<R: Read, W: ResponseWriter<Error = R::Error>>(
        &self,
        _state: &(),
        _path_parameters: (),
        request: Request<'_, R>,
        response_writer: W,
    ) -> Result<ResponseSent, W::Error> {
        mark_ui_served();
        log_http(&request.parts, "UI");
        picoserve::response::Response::ok(UI_HTML)
            .with_content_type("text/html; charset=utf-8")
            .with_headers(("Cache-Control", "no-store"))
            .write_to(request.body_connection.finalize().await?, response_writer)
            .await
    }
}

fn ui_page() -> impl picoserve::routing::MethodHandler {
    get_service(MarkUi)
}

fn mark_ui_served() {
    SERVED_UI.store(true, Ordering::Relaxed);
    LAST_UI_MS.store(Instant::now().as_millis() as u32, Ordering::Relaxed);
}

fn apple_probe_done() -> bool {
    if !SERVED_UI.load(Ordering::Relaxed) {
        return false;
    }
    let last = LAST_UI_MS.load(Ordering::Relaxed);
    let now = Instant::now().as_millis() as u32;
    now.wrapping_sub(last) < UI_CAPTIVE_MS
}

/// 302 to the Pico IP. Android treats this as captive and opens that URL
/// (so Chrome/mobile-data DNS never sees scoreboard.com).
enum ProbeReply {
    Redirect,
    AppleDone,
}

impl IntoResponse for ProbeReply {
    async fn write_to<R: Read, W: ResponseWriter<Error = R::Error>>(
        self,
        connection: picoserve::response::Connection<'_, R>,
        response_writer: W,
    ) -> Result<ResponseSent, W::Error> {
        match self {
            Self::Redirect => {
                (
                    StatusCode::FOUND,
                    ("Location", PORTAL_URL),
                    ("Cache-Control", "no-store"),
                    PORTAL_URL,
                )
                    .write_to(connection, response_writer)
                    .await
            }
            Self::AppleDone => {
                (
                    ("Content-Type", "text/html"),
                    ("Cache-Control", "no-store"),
                    APPLE_SUCCESS,
                )
                    .write_to(connection, response_writer)
                    .await
            }
        }
    }
}

struct AppleProbe;

impl picoserve::routing::RequestHandlerService for AppleProbe {
    async fn call_request_handler_service<R: Read, W: ResponseWriter<Error = R::Error>>(
        &self,
        _state: &(),
        _path_parameters: (),
        request: Request<'_, R>,
        response_writer: W,
    ) -> Result<ResponseSent, W::Error> {
        let done = apple_probe_done();
        log_http(&request.parts, if done { "apple-success" } else { "302" });
        let reply = if done {
            ProbeReply::AppleDone
        } else {
            ProbeReply::Redirect
        };
        reply
            .write_to(request.body_connection.finalize().await?, response_writer)
            .await
    }
}

fn apple_probe() -> impl picoserve::routing::MethodHandler {
    get_service(AppleProbe)
}

/// Unknown paths (OS captive probes we didn't list) 302 to the scoreboard UI.
struct PortalFallback;

impl PathRouterService for PortalFallback {
    async fn call_path_router_service<R: Read, W: ResponseWriter<Error = R::Error>>(
        &self,
        _state: &(),
        _current_path_parameters: (),
        _path: Path<'_>,
        request: Request<'_, R>,
        response_writer: W,
    ) -> Result<ResponseSent, W::Error> {
        log_http(&request.parts, "302");
        ProbeReply::Redirect
            .write_to(request.body_connection.finalize().await?, response_writer)
            .await
    }
}

impl AppBuilder for AppProps {
    type PathRouter = impl picoserve::routing::PathRouter;

    fn build_app(self) -> picoserve::Router<Self::PathRouter> {
        let cmd = self.cmd;
        let scoreboard = self.scoreboard;
        #[cfg(feature = "ota")]
        let flash = self.flash;
        #[cfg(feature = "ota")]
        let watchdog = self.watchdog;
        let router = picoserve::Router::from_service(PortalFallback)
            .route("/", ui_page())
            .route("/index.html", ui_page())
            .route("/hotspot-detect.html", apple_probe())
            .route("/hotspotdetect.html", apple_probe())
            .route("/library/test/success.html", apple_probe())
            .route(
                "/led/on",
                post(move || async move {
                    let _ = cmd.send(Command::LedOn).await;
                    "OK"
                }),
            )
            .route(
                "/led/off",
                post(move || async move {
                    let _ = cmd.send(Command::LedOff).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/start-stop",
                post(move || async move {
                    let _ = cmd.send(Command::StartStop).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/start",
                post(move || async move {
                    let _ = cmd.send(Command::Start).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/stop",
                post(move || async move {
                    let _ = cmd.send(Command::Stop).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/reset",
                post(move || async move {
                    let _ = cmd.send(Command::Reset).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/home-inc",
                post(move || async move {
                    let _ = cmd.send(Command::HomeInc).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/home-dec",
                post(move || async move {
                    let _ = cmd.send(Command::HomeDec).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/away-inc",
                post(move || async move {
                    let _ = cmd.send(Command::AwayInc).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/away-dec",
                post(move || async move {
                    let _ = cmd.send(Command::AwayDec).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/scores-zero",
                post(move || async move {
                    let _ = cmd.send(Command::ScoresZero).await;
                    "OK"
                }),
            )
            .route(
                "/api/ctrl/aux",
                post(move || async move {
                    let _ = cmd.send(Command::Aux).await;
                    "OK"
                }),
            )
            .route(
                (
                    "/api/timer/set",
                    parse_path_segment::<u8>(),
                    parse_path_segment::<u8>(),
                ),
                post(move |(min, sec)| async move {
                    let _ = cmd.send(Command::SetTimer { min, sec }).await;
                    "OK"
                }),
            )
            .route(
                "/api/status",
                get(move || async move {
                    let mut s = scoreboard.0.lock().await;
                    s.refresh_running();
                    Json(status_of(*s))
                }),
            )
            .route("/api/events", get_service(EventsService { scoreboard }));
        #[cfg(feature = "ota")]
        {
            router.route(
                "/api/ota",
                post_service(ota::OtaService { flash, watchdog }),
            )
        }
        #[cfg(not(feature = "ota"))]
        {
            router
        }
    }
}

/// MM:SS as a serde string without alloc.
struct TimeStr {
    buf: [u8; 5],
}

impl TimeStr {
    fn from_parts(min: u8, sec: u8) -> Self {
        let min = min.min(99);
        let sec = sec.min(59);
        Self {
            buf: [
                b'0' + min / 10,
                b'0' + min % 10,
                b':',
                b'0' + sec / 10,
                b'0' + sec % 10,
            ],
        }
    }
}

impl serde::Serialize for TimeStr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = core::str::from_utf8(&self.buf).unwrap_or("00:00");
        serializer.serialize_str(s)
    }
}

#[derive(serde::Serialize)]
struct StatusJson {
    time: TimeStr,
    running: bool,
    home: u16,
    away: u16,
    led: bool,
    sim: bool,
    ver: &'static str,
    git: &'static str,
    date: &'static str,
    age_ms: u32,
}

fn status_of(s: ScoreboardState) -> StatusJson {
    StatusJson {
        time: TimeStr::from_parts(s.minutes, s.seconds),
        running: s.running,
        home: s.home,
        away: s.away,
        led: s.led,
        sim: cfg!(feature = "simulate"),
        ver: VERSION,
        git: GIT_SHORT,
        date: GIT_DATE,
        age_ms: s.age_ms(),
    }
}

struct EventsService {
    scoreboard: SharedScoreboard,
}

impl picoserve::routing::RequestHandlerService for EventsService {
    async fn call_request_handler_service<R: Read, W: ResponseWriter<Error = R::Error>>(
        &self,
        _state: &(),
        _path_parameters: (),
        request: Request<'_, R>,
        response_writer: W,
    ) -> Result<ResponseSent, W::Error> {
        log_http(&request.parts, "events");
        let connection = request.body_connection.finalize().await?;
        let Some(rx) = EVENTS.receiver() else {
            log::warn!(
                "sse: rejected 503 busy, {}/{} streams open",
                MAX_EVENT_STREAMS,
                MAX_EVENT_STREAMS
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ("Cache-Control", "no-store"),
                "busy",
            )
                .write_to(connection, response_writer)
                .await;
        };
        let live = SSE_LIVE.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        log::info!("sse: open {}/{}", live, MAX_EVENT_STREAMS);
        EventStream(StatusEvents {
            scoreboard: self.scoreboard,
            rx,
        })
        .write_to(connection, response_writer)
        .await
    }
}

struct StatusEvents {
    scoreboard: SharedScoreboard,
    rx: embassy_sync::watch::Receiver<'static, Cs, (), MAX_EVENT_STREAMS>,
}

/// Runs when the stream ends: client gone, write timeout, or socket timeout.
impl Drop for StatusEvents {
    fn drop(&mut self) {
        let live = SSE_LIVE.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
        log::info!("sse: close {}/{}", live, MAX_EVENT_STREAMS);
    }
}

impl StatusEvents {
    async fn write_snapshot<W: Write>(
        &self,
        writer: &mut EventWriter<'_, W>,
    ) -> Result<(), W::Error> {
        let body = {
            let mut s = self.scoreboard.0.lock().await;
            s.refresh_running();
            status_of(*s)
        };
        writer.write_event("status", Json(body)).await?;
        writer.flush().await
    }

    /// How long until an unchanged clock should flip to stopped.
    /// A quiet UART never calls `set_clock`, and `/api/status` is no longer polled.
    async fn stop_wait(&self) -> Duration {
        let (running, age) = {
            let s = self.scoreboard.0.lock().await;
            (s.running, s.age_ms() as u64)
        };
        if !running {
            return Duration::from_secs(30);
        }
        if age >= STOPPED_AFTER_MS {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(STOPPED_AFTER_MS - age)
        }
    }
}

impl EventSource for StatusEvents {
    async fn write_events<W: Write>(
        mut self,
        mut writer: EventWriter<'_, W>,
    ) -> Result<(), W::Error> {
        // Drop signals from before this connection. The snapshot below is live.
        self.rx.try_changed();
        self.write_snapshot(&mut writer).await?;
        loop {
            let stop_in = self.stop_wait().await;
            match select3(
                self.rx.changed(),
                Timer::after_secs(10),
                Timer::after(stop_in),
            )
            .await
            {
                Either3::First(()) => self.write_snapshot(&mut writer).await?,
                Either3::Second(()) => writer.write_keepalive().await?,
                // Quiet UART never calls `set_clock`. `heartbeat_task` refreshes
                // `running` about once a second, then can block on the CYW43 LED.
                // This arm publishes the flip to stopped at the 2 s mark.
                Either3::Third(()) => {
                    {
                        let mut s = self.scoreboard.0.lock().await;
                        s.refresh_running();
                    }
                    if self.rx.try_changed().is_some() {
                        self.write_snapshot(&mut writer).await?;
                    }
                }
            }
        }
    }
}

async fn pulse(pin: &mut Output<'static>) {
    pulse_with(pin, BUTTON_PULSE).await;
}

async fn pulse_with(pin: &mut Output<'static>, timing: PulseTiming) {
    pin.set_high();
    Timer::after_millis(timing.on_ms).await;
    pin.set_low();
    // Hold low before the next pulse so back-to-back trains (set-timer
    // min/sec) give the board a distinct edge each time.
    Timer::after_millis(timing.off_ms).await;
}

async fn blink_onboard(control: SharedControl, hold_led: bool) {
    if hold_led {
        return;
    }
    control.0.lock().await.gpio_set(0, true).await;
    Timer::after_millis(PULSE_MS).await;
    control.0.lock().await.gpio_set(0, false).await;
}

// Check-in watchdog. Each required task stamps its own millisecond counter
// every loop. `watchdog_task` feeds the 8 s hardware watchdog once a second
// only while every required stamp is newer than WATCHDOG_DEADLINE_MS;
// otherwise it stops feeding and the hardware watchdog resets the chip.
// Required tasks are the ones whose loops are bounded: `board_task` and
// `read_serial` (hardware) wait on a channel / UART read that can be idle for
// a long time, so those waits have timeouts and still stamp. `heartbeat_task`
// loops about once a second, `timer_task` (simulate) once a second.
// Not required: `wifi_task` / `net_task` (driver runners with no loop of
// ours), the `web_task` pool (blocks on accept when idle, or holds an SSE
// stream), and DHCP/DNS/mDNS (block on recv). Stamps start at boot time so a
// task that has not run yet is not stale. OTA flash writes feed the watchdog
// themselves (ota.rs), so an upload cannot trip it.
const WATCHDOG_DEADLINE_MS: u32 = 5_000;

static CHECKIN_BOARD: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);
static CHECKIN_HEARTBEAT: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);
#[cfg(not(feature = "simulate"))]
static CHECKIN_SERIAL: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);
#[cfg(feature = "simulate")]
static CHECKIN_TIMER: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

fn check_in(slot: &portable_atomic::AtomicU32) {
    slot.store(now_ms(), Ordering::Relaxed);
}

/// Call once at boot, before the tasks are spawned.
fn checkins_init() {
    check_in(&CHECKIN_BOARD);
    check_in(&CHECKIN_HEARTBEAT);
    #[cfg(not(feature = "simulate"))]
    check_in(&CHECKIN_SERIAL);
    #[cfg(feature = "simulate")]
    check_in(&CHECKIN_TIMER);
}

/// Name of the first required task that has not checked in within the deadline.
fn stale_task(now: u32) -> Option<&'static str> {
    let required: [(&'static str, &portable_atomic::AtomicU32); 3] = [
        ("board_task", &CHECKIN_BOARD),
        ("heartbeat_task", &CHECKIN_HEARTBEAT),
        #[cfg(not(feature = "simulate"))]
        ("read_serial", &CHECKIN_SERIAL),
        #[cfg(feature = "simulate")]
        ("timer_task", &CHECKIN_TIMER),
    ];
    required
        .iter()
        .find(|(_, slot)| {
            watchdog::is_stale(now, slot.load(Ordering::Relaxed), WATCHDOG_DEADLINE_MS)
        })
        .map(|(name, _)| *name)
}

/// Pico W onboard LED (CYW43 GPIO 0). Solid if the UI turned it on; otherwise a 1 Hz heartbeat.
#[embassy_executor::task]
async fn heartbeat_task(control: SharedControl, scoreboard: SharedScoreboard) -> ! {
    loop {
        check_in(&CHECKIN_HEARTBEAT);
        let hold = {
            let mut s = scoreboard.0.lock().await;
            let was = s.running;
            s.refresh_running();
            if was && !s.running {
                log::info!("clock: unchanged >=2 s -> stopped");
            }
            s.led
        };
        if hold {
            control.0.lock().await.gpio_set(0, true).await;
            Timer::after_millis(200).await;
            continue;
        }
        control.0.lock().await.gpio_set(0, true).await;
        Timer::after_millis(80).await;
        if !scoreboard.0.lock().await.led {
            control.0.lock().await.gpio_set(0, false).await;
        }
        Timer::after_millis(920).await;
    }
}

#[embassy_executor::task]
async fn board_task(
    mut io: Io,
    control: SharedControl,
    scoreboard: SharedScoreboard,
    receiver: Receiver<'static, Cs, Command, 8>,
) -> ! {
    let mut pending_home_dec = 0u16;
    let mut pending_away_dec = 0u16;
    let mut pending_min: i16 = 0;
    let mut pending_sec: i16 = 0;
    // Hardware set-timer in progress: requested time, and pulses sent per direction
    // [min+, min-, sec+, sec-]. Logged with the UART readback when the train ends.
    #[cfg(not(feature = "simulate"))]
    let mut set_log: Option<(u8, u8, [u16; 4])> = None;
    loop {
        check_in(&CHECKIN_BOARD);
        #[cfg(not(feature = "simulate"))]
        if pending_min == 0 && pending_sec == 0 {
            if let Some((rm, rs, p)) = set_log.take() {
                // UART confirms a pulse on its next frame, so this readback can
                // lag the last pulse by one frame interval.
                let s = scoreboard.0.lock().await;
                log::info!(
                    "timer: set {:02}:{:02} done pulses min+{} min-{} sec+{} sec-{} uart readback {:02}:{:02}",
                    rm, rs, p[0], p[1], p[2], p[3], s.minutes, s.seconds
                );
            }
        }

        let has_pending =
            pending_home_dec > 0 || pending_away_dec > 0 || pending_min != 0 || pending_sec != 0;
        let cmd = if has_pending {
            receiver.try_receive().ok()
        } else {
            // Time-bounded so an idle command channel still lets the loop
            // check in with the watchdog. A timeout is the same as no command.
            match with_timeout(Duration::from_millis(500), receiver.receive()).await {
                Ok(cmd) => Some(cmd),
                Err(_) => None,
            }
        };

        if let Some(cmd) = cmd {
            match cmd {
                Command::LedOn => {
                    control.0.lock().await.gpio_set(0, true).await;
                    {
                        let mut s = scoreboard.0.lock().await;
                        s.led = true;
                        s.publish();
                    }
                    log::info!("gpio: led on");
                }
                Command::LedOff => {
                    control.0.lock().await.gpio_set(0, false).await;
                    {
                        let mut s = scoreboard.0.lock().await;
                        s.led = false;
                        s.publish();
                    }
                    log::info!("gpio: led off");
                }
                Command::StartStop | Command::Start | Command::Stop => {
                    let led = scoreboard.0.lock().await.led;
                    #[cfg(feature = "simulate")]
                    {
                        pulse(&mut io.start).await;
                        blink_onboard(control, led).await;
                        let mut s = scoreboard.0.lock().await;
                        let start = match cmd {
                            Command::Start => true,
                            Command::Stop => false,
                            _ => !s.running,
                        };
                        s.last_change = if start { Some(Instant::now()) } else { None };
                        s.refresh_running();
                        log::info!("timer: sim running={}", s.running);
                    }
                    #[cfg(not(feature = "simulate"))]
                    {
                        // GP1 is a toggle. Pulse only when the effective run
                        // state disagrees. UART `running` lags (next tick, or
                        // up to 2 s freeze), so a pending desired state covers
                        // retries until confirmation. Never write `running`.
                        let (pulse_needed, running, pending) = {
                            let mut s = scoreboard.0.lock().await;
                            let want = match cmd {
                                Command::Start => Some(true),
                                Command::Stop => Some(false),
                                _ => None,
                            };
                            let pulse_needed = s.start_stop_pulse_for(want);
                            (pulse_needed, s.running, s.pending_running)
                        };
                        if pulse_needed {
                            pulse(&mut io.start).await;
                        }
                        blink_onboard(control, led).await;
                        log::info!(
                            "gpio: start/stop pulse={} was_running={} pending={:?}",
                            pulse_needed,
                            running,
                            pending
                        );
                    }
                }
                Command::HomeInc => {
                    let (do_hw, led) = {
                        let mut s = scoreboard.0.lock().await;
                        let do_hw = s.home < SCORE_MAX;
                        if do_hw {
                            s.home += 1;
                            s.publish();
                        }
                        (do_hw, s.led)
                    };
                    if do_hw {
                        if pending_home_dec > 0 {
                            pending_home_dec -= 1;
                        } else {
                            pulse(&mut io.home_inc).await;
                        }
                        blink_onboard(control, led).await;
                        log::info!("gpio: home +");
                    }
                }
                Command::HomeDec => {
                    let (do_hw, led) = {
                        let mut s = scoreboard.0.lock().await;
                        let do_hw = s.home > 0;
                        if do_hw {
                            s.home -= 1;
                            s.publish();
                        }
                        (do_hw, s.led)
                    };
                    if do_hw {
                        if pending_home_dec > 0 {
                            pending_home_dec = pending_home_dec.saturating_add(1);
                        } else {
                            pulse(&mut io.home_dec).await;
                        }
                        blink_onboard(control, led).await;
                        log::info!("gpio: home -");
                    }
                }
                Command::AwayInc => {
                    let (do_hw, led) = {
                        let mut s = scoreboard.0.lock().await;
                        let do_hw = s.away < SCORE_MAX;
                        if do_hw {
                            s.away += 1;
                            s.publish();
                        }
                        (do_hw, s.led)
                    };
                    if do_hw {
                        if pending_away_dec > 0 {
                            pending_away_dec -= 1;
                        } else {
                            pulse(&mut io.away_inc).await;
                        }
                        blink_onboard(control, led).await;
                        log::info!("gpio: away +");
                    }
                }
                Command::AwayDec => {
                    let (do_hw, led) = {
                        let mut s = scoreboard.0.lock().await;
                        let do_hw = s.away > 0;
                        if do_hw {
                            s.away -= 1;
                            s.publish();
                        }
                        (do_hw, s.led)
                    };
                    if do_hw {
                        if pending_away_dec > 0 {
                            pending_away_dec = pending_away_dec.saturating_add(1);
                        } else {
                            pulse(&mut io.away_dec).await;
                        }
                        blink_onboard(control, led).await;
                        log::info!("gpio: away -");
                    }
                }
                Command::ScoresZero => {
                    let (home, away, led) = {
                        let mut s = scoreboard.0.lock().await;
                        let home = s.home.min(SCORE_MAX);
                        let away = s.away.min(SCORE_MAX);
                        s.home = 0;
                        s.away = 0;
                        s.publish();
                        (home, away, s.led)
                    };
                    pending_home_dec = 0;
                    pending_away_dec = 0;
                    pulse(&mut io.clear).await;
                    blink_onboard(control, led).await;
                    log::info!("gpio: scores 0 (was {}-{})", home, away);
                }
                Command::Reset => {
                    pending_min = 0;
                    pending_sec = 0;
                    #[cfg(not(feature = "simulate"))]
                    if let Some((rm, rs, p)) = set_log.take() {
                        log::info!(
                            "timer: set {:02}:{:02} cancelled by reset after pulses min+{} min-{} sec+{} sec-{}",
                            rm, rs, p[0], p[1], p[2], p[3]
                        );
                    }
                    #[cfg(feature = "simulate")]
                    {
                        let mut s = scoreboard.0.lock().await;
                        s.last_change = None;
                        s.refresh_running();
                        log::info!("timer: sim reset stop {:02}:{:02}", s.minutes, s.seconds);
                    }
                    let led = {
                        let mut s = scoreboard.0.lock().await;
                        s.pending_running = None;
                        s.pending_at = None;
                        s.led
                    };
                    pulse(&mut io.reset).await;
                    blink_onboard(control, led).await;
                    #[cfg(not(feature = "simulate"))]
                    log::info!("gpio: pulse reset");
                }
                Command::SetTimer { min, sec } => {
                    let min = min.min(99);
                    let sec = sec.min(59);
                    #[cfg(feature = "simulate")]
                    {
                        let mut s = scoreboard.0.lock().await;
                        s.set_clock(min, sec);
                        s.last_change = None;
                        s.refresh_running();
                        log::info!("timer: sim set {:02}:{:02}", min, sec);
                    }
                    #[cfg(not(feature = "simulate"))]
                    {
                        // Min/sec pulses take up to ~30 s. A running clock would
                        // tick during that train and land off-target, so freeze
                        // first, then snapshot UART.
                        let pulse_stop =
                            scoreboard.0.lock().await.start_stop_pulse_for(Some(false));
                        if pulse_stop {
                            pulse(&mut io.start).await;
                        }
                        // Hold "stopped" as the desired run state for the whole
                        // train, even when no stop pulse was needed. Our own
                        // min/sec pulses change UART MM:SS, which makes the
                        // UART-derived `running` look true on a stopped clock.
                        {
                            let mut s = scoreboard.0.lock().await;
                            s.pending_running = Some(false);
                            s.pending_at = Some(Instant::now());
                        }
                        let s = scoreboard.0.lock().await;
                        pending_min = min as i16 - s.minutes as i16;
                        pending_sec = sec as i16 - s.seconds as i16;
                        if let Some((rm, rs, p)) = set_log.take() {
                            log::info!(
                                "timer: set {:02}:{:02} superseded after pulses min+{} min-{} sec+{} sec-{}",
                                rm, rs, p[0], p[1], p[2], p[3]
                            );
                        }
                        set_log = Some((min, sec, [0; 4]));
                        log::info!(
                            "timer: set {:02}:{:02} from uart {:02}:{:02} dmin={} dsec={} stop_pulse={}",
                            min,
                            sec,
                            s.minutes,
                            s.seconds,
                            pending_min,
                            pending_sec,
                            pulse_stop
                        );
                    }
                }
                Command::Aux => {
                    let led = scoreboard.0.lock().await.led;
                    pulse(&mut io.aux).await;
                    blink_onboard(control, led).await;
                    log::info!("gpio: pulse aux (buzzer)");
                }
            }
            continue;
        }

        if pending_home_dec > 0 {
            pulse(&mut io.home_dec).await;
            pending_home_dec -= 1;
        } else if pending_away_dec > 0 {
            pulse(&mut io.away_dec).await;
            pending_away_dec -= 1;
        } else if pending_min != 0 || pending_sec != 0 {
            #[cfg(not(feature = "simulate"))]
            {
                // A /start mid-sequence would let the clock tick again;
                // freeze before more min/sec pulses. Only a start requested
                // through the API shows up as pending `Some(true)`. UART
                // `running` is not trusted here: the set pulses themselves
                // change MM:SS, so it reads running on a stopped clock, and
                // re-stopping on it would toggle GP1 and start the clock.
                // Do not recompute deltas from UART here: confirmation lags
                // and would double-count pulses already emitted.
                let restart = {
                    let mut s = scoreboard.0.lock().await;
                    s.refresh_running();
                    if s.pending_running == Some(true) {
                        let pulse_needed = s.start_stop_pulse_for(Some(false));
                        pulse_needed
                    } else {
                        // Keep "stopped" pending so the 2 s pending timeout
                        // cannot expose the UART-derived running flag, and so
                        // a /stop during the train does not pulse.
                        s.pending_running = Some(false);
                        s.pending_at = Some(Instant::now());
                        false
                    }
                };
                if restart {
                    pulse(&mut io.start).await;
                    log::info!("timer: set re-stop pulse");
                    continue;
                }
            }
            if pending_min > 0 {
                pulse_with(&mut io.min_inc, SET_PULSE).await;
                pending_min -= 1;
                #[cfg(not(feature = "simulate"))]
                if let Some((_, _, p)) = set_log.as_mut() {
                    p[0] += 1;
                }
            } else if pending_min < 0 {
                pulse_with(&mut io.min_dec, SET_PULSE).await;
                pending_min += 1;
                #[cfg(not(feature = "simulate"))]
                if let Some((_, _, p)) = set_log.as_mut() {
                    p[1] += 1;
                }
            } else if pending_sec > 0 {
                pulse_with(&mut io.sec_inc, SET_PULSE).await;
                pending_sec -= 1;
                #[cfg(not(feature = "simulate"))]
                if let Some((_, _, p)) = set_log.as_mut() {
                    p[2] += 1;
                }
            } else if pending_sec < 0 {
                pulse_with(&mut io.sec_dec, SET_PULSE).await;
                pending_sec += 1;
                #[cfg(not(feature = "simulate"))]
                if let Some((_, _, p)) = set_log.as_mut() {
                    p[3] += 1;
                }
            }
        }
    }
}

#[cfg(feature = "simulate")]
#[embassy_executor::task]
async fn timer_task(scoreboard: SharedScoreboard) -> ! {
    loop {
        check_in(&CHECKIN_TIMER);
        Timer::after_secs(1).await;
        let mut s = scoreboard.0.lock().await;
        if s.running {
            let min = s.minutes;
            let sec = s.seconds;
            if sec > 0 {
                s.set_clock(min, sec - 1);
            } else if min > 0 {
                s.set_clock(min - 1, 59);
            } else {
                s.last_change = None;
                s.refresh_running();
                log::info!("timer: sim reached 00:00");
            }
        }
    }
}

#[cfg(not(feature = "simulate"))]
#[embassy_executor::task]
async fn read_serial(
    mut rx: embassy_rp::uart::UartRx<'static, embassy_rp::uart::Async>,
    scoreboard: SharedScoreboard,
) -> ! {
    // One byte per read: embassy-rp `read` only returns once the buffer is
    // full, so a larger buffer would hold finished frames until it filled.
    // The RX FIFO covers the gap between reads at 38400.
    let mut dma_buf = [0u8; 1];
    let mut framer = ClockFramer::new();
    let mut last_logged = [0u8; PACKET_LEN];
    let mut have_logged = false;
    let mut last_raw = Instant::now();
    let mut skip = [0u8; 16];
    let mut skip_n = 0usize;
    // Counters for the 10 s `uart: summary` line.
    let mut ok_frames = 0u32;
    let mut rejected = 0u32;
    let mut skipped = 0u32;
    let mut errors = 0u32;
    // Gap since the previous good (valid) frame. Reads are one byte, so each
    // frame is handled as soon as its last byte arrives.
    let mut prev_frame: Option<Instant> = None;
    let mut last_interval_ms = 0u32;
    let mut min_interval_ms = u32::MAX;
    let mut max_interval_ms = 0u32;
    let mut last_summary = Instant::now();
    log::info!("uart: UART1 38400 GP21 RX (GP20 TX)");
    loop {
        // The scoreboard can be off or silent for long periods. Time out the
        // read so this task still checks in with the watchdog while idle.
        let read = match with_timeout(Duration::from_secs(1), rx.read(&mut dma_buf)).await {
            Ok(r) => r,
            Err(_) => {
                check_in(&CHECKIN_SERIAL);
                continue;
            }
        };
        check_in(&CHECKIN_SERIAL);
        match read {
            Ok(_) => {
                let now = Instant::now();
                if now.saturating_duration_since(last_summary).as_millis() >= 10_000 {
                    last_summary = now;
                    let min_ms = if min_interval_ms == u32::MAX {
                        0
                    } else {
                        min_interval_ms
                    };
                    log::info!(
                        "uart: summary ok={} rejected={} skipped={} errors={} interval_ms last={} min={} max={}",
                        ok_frames,
                        rejected,
                        skipped,
                        errors,
                        last_interval_ms,
                        min_ms,
                        max_interval_ms
                    );
                    min_interval_ms = u32::MAX;
                    max_interval_ms = 0;
                }
                if now.saturating_duration_since(last_raw).as_millis() >= 2000 {
                    last_raw = now;
                    let mut hex = [0u8; 95];
                    let n = write_hex(&dma_buf, &mut hex);
                    log::debug!(
                        "uart: raw {}",
                        core::str::from_utf8(&hex[..n]).unwrap_or("?")
                    );
                }
                for &byte in dma_buf.iter() {
                    let (packet_buf, clock) = match framer.push(byte) {
                        Push::Partial => continue,
                        Push::Frame(pkt, clock) => (pkt, clock),
                        Push::Skip => {
                            skipped = skipped.wrapping_add(1);
                            skip[skip_n] = byte;
                            skip_n += 1;
                            if skip_n == skip.len() {
                                let mut hex = [0u8; 47];
                                let n = write_hex(&skip, &mut hex);
                                log::debug!(
                                    "uart: skip {}",
                                    core::str::from_utf8(&hex[..n]).unwrap_or("?")
                                );
                                skip_n = 0;
                            }
                            continue;
                        }
                    };
                    // `Frame(_, None)` is either a rejected frame (already
                    // rescanned by the framer) or a valid frame held until a
                    // jump is confirmed. Only the first is a reject.
                    if parse_clock_packet(&packet_buf).is_none() {
                        rejected = rejected.wrapping_add(1);
                        let why = if packet_buf[PACKET_MIN_INDEX] > 99 {
                            "minutes > 99"
                        } else {
                            "seconds > 59"
                        };
                        let mut hex = [0u8; 17];
                        let n = write_hex(&packet_buf, &mut hex);
                        log::warn!(
                            "uart: rejected frame {} ({}), rescanning",
                            core::str::from_utf8(&hex[..n]).unwrap_or("?"),
                            why
                        );
                        continue;
                    }
                    ok_frames = ok_frames.wrapping_add(1);
                    let frame_at = Instant::now();
                    if let Some(prev) = prev_frame {
                        let gap = frame_at.saturating_duration_since(prev).as_millis();
                        let gap = gap.min(u32::MAX as u64) as u32;
                        last_interval_ms = gap;
                        min_interval_ms = min_interval_ms.min(gap);
                        max_interval_ms = max_interval_ms.max(gap);
                    }
                    prev_frame = Some(frame_at);
                    let Some((minutes, seconds)) = clock else {
                        log::debug!("uart: valid frame held until the next frame confirms it");
                        continue;
                    };
                    let mut s = scoreboard.0.lock().await;
                    s.set_clock(minutes, seconds);
                    let running = s.running;
                    drop(s);
                    if !have_logged || packet_buf != last_logged {
                        last_logged = packet_buf;
                        have_logged = true;
                        log::debug!(
                            "uart: {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} -> {:02}:{:02} running={}",
                            packet_buf[0],
                            packet_buf[1],
                            packet_buf[2],
                            packet_buf[3],
                            packet_buf[4],
                            packet_buf[5],
                            minutes,
                            seconds,
                            running
                        );
                    }
                }
            }
            Err(e) => {
                errors = errors.wrapping_add(1);
                log::warn!("uart: {:?}", e);
                framer.reset();
            }
        }
    }
}

/// USB CDC is read/write: logs out, `ENTERBOOTLOADER` in (reboots to UF2 BOOTSEL).
#[cfg(feature = "usb-log")]
struct BootCmd;

#[cfg(feature = "usb-log")]
impl embassy_usb_logger::ReceiverHandler for BootCmd {
    fn new() -> Self {
        Self
    }

    async fn handle_data(&self, data: &[u8]) {
        const CMD: &[u8] = b"ENTERBOOTLOADER";
        static MATCH: BlockingMutex<CriticalSectionRawMutex, Cell<usize>> =
            BlockingMutex::new(Cell::new(0));
        let hit = MATCH.lock(|c| {
            for &b in data {
                let n = c.get();
                if n < CMD.len() && b == CMD[n] {
                    c.set(n + 1);
                    if n + 1 == CMD.len() {
                        c.set(0);
                        return true;
                    }
                } else if b == CMD[0] {
                    c.set(1);
                } else {
                    c.set(0);
                }
            }
            false
        });
        if hit {
            log::info!("usb: ENTERBOOTLOADER -> USB BOOTSEL");
            embassy_rp::rom_data::reset_to_usb_boot(0, 0);
        }
    }
}

#[embassy_executor::task]
async fn watchdog_task(wdg: SharedWatchdog) -> ! {
    // Feed only while every required task has checked in recently (see the
    // check-in scheme above `heartbeat_task`). Log a stale task once, when it
    // first goes stale, not every second.
    let mut warned = false;
    loop {
        match stale_task(now_ms()) {
            None => {
                warned = false;
                wdg.lock().await.feed(Duration::from_secs(8));
            }
            Some(name) => {
                if !warned {
                    warned = true;
                    log::warn!("watchdog: stale {}, letting the watchdog reset", name);
                }
            }
        }
        Timer::after_secs(1).await;
    }
}

#[cfg(feature = "usb-log")]
#[embassy_executor::task]
async fn logger_task(usb: embassy_rp::Peri<'static, embassy_rp::peripherals::USB>) {
    let driver = embassy_rp::usb::Driver::new(usb, Irqs);
    embassy_usb_logger::run!(1024, log::LevelFilter::Info, driver, BootCmd);
}

#[embassy_executor::task]
async fn wifi_task(
    runner: cyw43::Runner<'static, cyw43::SpiBus<Output<'static>, PioSpi<'static, PIO0, 0>>>,
) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_task(mut stack: embassy_net::Runner<'static, cyw43::NetDriver<'static>>) -> ! {
    stack.run().await
}

#[embassy_executor::task(pool_size = WEB_TASK_POOL_SIZE)]
async fn web_task(
    task_id: usize,
    stack: embassy_net::Stack<'static>,
    app: &'static AppRouter<AppProps>,
    config: &'static picoserve::Config,
) -> ! {
    let mut tcp_rx_buffer = [0; 1024];
    let mut tcp_tx_buffer = [0; 1024];
    let mut http_buffer = [0; 2048];
    loop {
        let mut socket =
            embassy_net::tcp::TcpSocket::new(stack, &mut tcp_rx_buffer, &mut tcp_tx_buffer);
        // picoserve's listen_and_serve hardcodes 45s idle. A closed laptop tab
        // that misses RST would pin a worker that long and block reconnects.
        socket.set_timeout(Some(Duration::from_secs(60)));
        socket.set_keep_alive(None);
        // Status writes are one small segment per visible change (about once a
        // second while the clock is counting, or a keepalive every 10 s).
        // Nagle would hold that segment until the phone ACKs the previous one.
        socket.set_nagle_enabled(false);
        if let Err(e) = socket.accept(80).await {
            log::warn!("http: worker {} accept {:?}", task_id, e);
            continue;
        }
        let remote = socket.remote_endpoint();
        let live = HTTP_LIVE.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        log::debug!(
            "http: connect {:?} live={}/{}{}",
            remote,
            live,
            WEB_TASK_POOL_SIZE,
            if live >= WEB_TASK_POOL_SIZE as u8 {
                " (pool full)"
            } else {
                ""
            }
        );
        let _ = picoserve::Server::new(app, config, &mut http_buffer)
            .serve(socket)
            .await;
        let live = HTTP_LIVE.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
        log::debug!("http: disconnect live={}/{}", live, WEB_TASK_POOL_SIZE);
    }
}

#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) {
    let p = embassy_rp::init(Default::default());

    // Drive every pulse line low before Wi-Fi comes up. Until a pin is an
    // output it is an input held by the pad pull-down, so configure the
    // outputs first and keep the pull-down on, so the line stays low
    // whenever the pin is not driven (reset, bootloader, before this point).
    let io = Io {
        start: Output::new(p.PIN_1, Level::Low),
        home_inc: Output::new(p.PIN_2, Level::Low),
        home_dec: Output::new(p.PIN_3, Level::Low),
        away_inc: Output::new(p.PIN_4, Level::Low),
        away_dec: Output::new(p.PIN_5, Level::Low),
        reset: Output::new(p.PIN_6, Level::Low),
        min_inc: Output::new(p.PIN_7, Level::Low),
        min_dec: Output::new(p.PIN_8, Level::Low),
        sec_inc: Output::new(p.PIN_9, Level::Low),
        sec_dec: Output::new(p.PIN_10, Level::Low),
        clear: Output::new(p.PIN_11, Level::Low),
        aux: Output::new(p.PIN_13, Level::Low),
    };
    io.hold_pulldowns();

    #[cfg(not(feature = "usb-log"))]
    defmt_log::init();

    // Why did we boot? Watchdog timeout/forced reset, power-on, RUN pin, or a
    // software/debugger PSM restart (OTA soft reset, probe-rs reset).
    let mut wdg = Watchdog::new(p.WATCHDOG);
    let reset_reason = match wdg.reset_reason() {
        Some(embassy_rp::watchdog::ResetReason::TimedOut) => "watchdog timeout",
        Some(embassy_rp::watchdog::ResetReason::Forced) => "watchdog forced",
        None => {
            let cr = embassy_rp::pac::VREG_AND_CHIP_RESET.chip_reset().read();
            if cr.had_por() {
                "power-on"
            } else if cr.had_run() {
                "RUN pin"
            } else if cr.had_psm_restart() {
                "PSM restart (software or debugger)"
            } else {
                "unknown"
            }
        }
    };

    // Override leftover bootloader WD (embassy example does this too).
    wdg.pause_on_debug(true);
    wdg.start(Duration::from_secs(8));
    let watchdog = make_static!(Mutex<Cs, Watchdog>, Mutex::new(wdg));
    checkins_init();
    spawner.spawn(watchdog_task(watchdog).unwrap());
    #[cfg(feature = "usb-log")]
    {
        spawner.spawn(logger_task(p.USB).unwrap());
        Timer::after_millis(200).await;
    }

    #[cfg(feature = "ota")]
    let flash: ota::SharedFlash = make_static!(
        BlockingMutex<NoopRawMutex, RefCell<Flash<'static, embassy_rp::peripherals::FLASH, Blocking, { ota::FLASH_SIZE }>>>,
        BlockingMutex::new(RefCell::new(Flash::<_, Blocking, { ota::FLASH_SIZE }>::new_blocking(
            p.FLASH,
        )))
    );
    log::info!(
        "boot: v{} {} {} fw={} ota={} portal={}",
        VERSION,
        GIT_SHORT,
        GIT_DATE,
        if cfg!(feature = "simulate") {
            "simulate"
        } else {
            "hardware"
        },
        cfg!(feature = "ota"),
        PORTAL_URL
    );
    log::info!("boot: reset reason: {}", reset_reason);
    #[cfg(feature = "ota")]
    ota::log_boot_state(flash);

    let fw = cyw43::aligned_bytes!("../cyw43-firmware/43439A0.bin");
    let clm = include_bytes!("../cyw43-firmware/43439A0_clm.bin");
    let nvram = cyw43::aligned_bytes!("../cyw43-firmware/nvram_rp2040.bin");

    let pwr = Output::new(p.PIN_23, Level::Low);
    let cs = Output::new(p.PIN_25, Level::High);
    let mut pio = Pio::new(p.PIO0, Irqs);
    let spi = cyw43_pio::PioSpi::new(
        &mut pio.common,
        pio.sm0,
        cyw43_pio::DEFAULT_CLOCK_DIVIDER,
        pio.irq0,
        cs,
        p.PIN_24,
        p.PIN_29,
        dma::Channel::new(p.DMA_CH0, Irqs),
    );

    let state = make_static!(cyw43::State, cyw43::State::new());
    let (net_device, mut control, wifi_runner) = cyw43::new(state, pwr, spi, fw, nvram).await;
    // Runner must be polling before any Control ioctl (init, AP, LED).
    spawner.spawn(wifi_task(wifi_runner).unwrap());
    control.init(clm).await;
    log::debug!("wifi: cyw43 init done");

    let scoreboard = SharedScoreboard(make_static!(
        Mutex<Cs, ScoreboardState>,
        Mutex::new(ScoreboardState::default())
    ));
    let control = SharedControl(make_static!(
        Mutex<Cs, Control<'static>>,
        Mutex::new(control)
    ));
    spawner.spawn(heartbeat_task(control, scoreboard).unwrap());

    let (stack, net_runner) = embassy_net::new(
        net_device,
        embassy_net::Config::ipv4_static(embassy_net::StaticConfigV4 {
            address: embassy_net::Ipv4Cidr::new(embassy_net::Ipv4Address::new(192, 168, 0, 1), 24),
            gateway: None,
            dns_servers: Default::default(),
        }),
        make_static!(
            embassy_net::StackResources<NET_SOCKETS>,
            embassy_net::StackResources::new()
        ),
        RoscRng.next_u64(),
    );

    spawner.spawn(net_task(net_runner).unwrap());

    log::debug!("wifi: starting AP '{}'", WIFI_SSID);
    control.0.lock().await.start_ap_open(WIFI_SSID, 6).await;
    log::info!(
        "wifi: AP up ssid={} ip=192.168.0.1 ch=6 sim={}",
        WIFI_SSID,
        cfg!(feature = "simulate")
    );

    spawner.spawn(net_services::dhcp_task(stack).unwrap());
    spawner.spawn(net_services::dns_task(stack).unwrap());
    spawner.spawn(net_services::mdns_task(stack).unwrap());

    let channel = make_static!(Channel<Cs, Command, 8>, Channel::new());

    spawner.spawn(board_task(io, control, scoreboard, channel.receiver()).unwrap());

    #[cfg(feature = "simulate")]
    spawner.spawn(timer_task(scoreboard).unwrap());

    #[cfg(not(feature = "simulate"))]
    {
        let mut uart_config = embassy_rp::uart::Config::default();
        uart_config.baudrate = 38400;
        // PCB: UART1 TX=GP20, RX=GP21 through the MAX3232.
        let uart = embassy_rp::uart::Uart::new(
            p.UART1,
            p.PIN_20,
            p.PIN_21,
            Irqs,
            p.DMA_CH2,
            p.DMA_CH1,
            uart_config,
        );
        let (_tx, rx) = uart.split();
        spawner.spawn(read_serial(rx, scoreboard).unwrap());
    }

    let app = make_static!(
        AppRouter<AppProps>,
        AppProps {
            cmd: channel.sender(),
            scoreboard,
            #[cfg(feature = "ota")]
            flash,
            #[cfg(feature = "ota")]
            watchdog,
        }
        .build_app()
    );

    let config = make_static!(
        picoserve::Config,
        picoserve::Config::new(picoserve::Timeouts {
            start_read_request: Duration::from_secs(2),
            persistent_start_read_request: Duration::from_secs(1),
            // OTA uploads stream ~512 KiB over the AP; keep reads alive between flash sectors.
            read_request: Duration::from_secs(30),
            write: Duration::from_secs(5),
        })
        .close_connection_after_response()
    );

    for task_id in 0..WEB_TASK_POOL_SIZE {
        spawner.spawn(web_task(task_id, stack, app, config).unwrap());
    }

    // Trial boot: commit only after AP + HTTP workers are up. A hang before this
    // leaves SWAP_MAGIC so the next watchdog/power-cycle reverts to the old image.
    // Do not wait for a client — a good box with nobody joined would roll back.
    #[cfg(feature = "ota")]
    {
        Timer::after_millis(10).await;
        ota::mark_booted(flash);
    }

    loop {
        Timer::after_millis(200).await;
        #[cfg(feature = "ota")]
        if ota::reset_pending() {
            // Let the HTTP OK response flush before soft-reset into embassy-boot.
            Timer::after_millis(500).await;
            log::info!("ota: soft reset into embassy-boot");
            cortex_m::peripheral::SCB::sys_reset();
        }
    }
}
