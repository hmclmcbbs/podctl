//! Daemon core. Owns the live `DeviceState`, the IPC server, and the
//! BT-link task. Most of the per-request dispatch happens here; the
//! actual `BlueZ` + L2CAP + `PipeWire` calls live in the sibling modules.

pub mod aap;
pub mod dbus;
mod link;
mod media;
pub mod mic;
mod scan;
mod server;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{RwLock, broadcast};
use tracing::{debug, info, warn};

use podctl::{
    Capabilities, ConvAwareness, DeviceState, Event, Mode, PressSide, Request, Response,
    ipc::ErrorCode, model::PressAction,
};

const EVENT_BUS_CAPACITY: usize = 64;

/// Minimum gap between two re-subscribe requests. The link watchdog and
/// every incoming `status` / `battery` may ask; the device only needs
/// one nudge.
const RESUBSCRIBE_COOLDOWN: Duration = Duration::from_secs(5);
/// How long a `status` / `battery` request waits for the dump it just
/// asked for. Long enough for a healthy link, short enough that the CLI
/// still feels instant.
const BATTERY_WAIT: Duration = Duration::from_millis(900);

const NO_POPUP: &str =
    "no popup process is listening — start it with 'systemctl --user enable --now podctl-popup'";

const NOT_IMPL: &str =
    "not implemented for this device — no verified AAP packet for this setting yet";

/// Drops a popup registration when its watch connection ends.
pub struct PopupGuard(Arc<Daemon>);

impl Drop for PopupGuard {
    fn drop(&mut self) {
        self.0.popup_listeners.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Daemon {
    state: RwLock<DeviceState>,
    events: broadcast::Sender<Event>,
    aap_stream: RwLock<Option<std::sync::Arc<podctl::l2cap::L2capStream>>>,
    last_resubscribe: Mutex<Option<Instant>>,
    /// Watch connections that declared `WatchRole::Popup`, i.e. processes
    /// that will actually draw a bubble for `Event::ShowPopup`.
    popup_listeners: AtomicUsize,
    media: media::Media,
    /// Rung by the AAP thread when it exits, so the link task looks at
    /// `BlueZ` right away instead of at its next poll.
    link_wake: tokio::sync::Notify,
    /// Bumped when the `AirPods` turn up without connecting, which no event
    /// says: watchers then get the whole state again.
    resync: tokio::sync::watch::Sender<u64>,
    /// Live EQ state (preset/status/backend), written by the EQ task.
    eq_status: std::sync::Arc<std::sync::RwLock<podctl::eq::EqStatus>>,
    /// The EQ manager, created lazily by `eq_init` (it runs async cleanup).
    eq: tokio::sync::Mutex<Option<podctl::eq::EqManager>>,
    /// Channel into the microphone supervisor. Written from the sync AAP
    /// reader thread, hence a std mutex rather than a tokio one.
    mic_tx: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<Vec<u8>>>>,
    /// Auto-connect bookkeeping: last attempt, and a window after a manual
    /// disconnect during which advertisements must not reconnect.
    auto_connect: std::sync::Mutex<AutoConnectState>,
    follow: std::sync::Mutex<FollowState>,
    /// Microphone status, kept out of `state` because the link loop rebuilds
    /// that every poll and would wipe it (same reason EQ has its own Arc).
    mic_state: std::sync::Arc<std::sync::RwLock<MicStatus>>,
    /// Last battery sample written to the history log.
    battery_log: std::sync::Mutex<Option<Instant>>,
    /// Set once we have put the routing back after WirePlumber fell back to
    /// the local speakers, so we re-assert once instead of fighting a user
    /// who deliberately picked another output.
    default_lost: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Default)]
struct MicStatus {
    status: String,
    error: String,
}

/// 「谁在放音就归谁」的状态机。
///
/// `armed` 的意义：必须**见过一次电脑没在放音**才允许抢耳机。手动断开之后
/// 立刻又在放的音频（用户还在放歌，只是想让手机接）不该被马上抢回来。
#[derive(Default)]
struct FollowState {
    armed: bool,
    /// 连续看到"电脑在放音"的轮数。
    playing: u32,
    /// 第一次看到"电脑没在放音"的时刻（用来等够再让出去）。
    idle_since: Option<Instant>,
    /// 上一次尝试连接的时刻（失败后别疯狂重试）。
    last_attempt: Option<Instant>,
    /// 这一轮音频已经试过几次连接了。
    attempts: u32,
    /// 上一次自己让位的时刻。让位后短暂"冷静期"内不再抢回 ——
    /// 断链瞬间 PipeWire 会把暂停的播放器短暂 uncork, 那是假信号。
    last_release: Option<Instant>,
    /// 这一轮连着是从什么时候开始的。刚连上的头几秒绝不让位:
    /// 链路/画质链还在建, 播放状态会短暂看不到。
    connected_since: Option<Instant>,
}

/// 连续几轮看到放音才动手。
///
/// 必须 >1：断开的那一瞬间 PipeWire 会把暂停的播放器短暂"解除暂停"
/// （目标 sink 消失了），那个 1 秒的假信号会让耳机刚交出去就被抢回来。
const STEAL_TICKS: u32 = 3;
/// 两次尝试连接之间至少隔这么久。
///
/// BlueZ 自己一次 paging 就要十几秒，这个间隔只是防止排队堆积。
const RETRY_EVERY: Duration = Duration::from_secs(3);
/// 一轮放音最多试几次，免得一直敲手机那扇门。
const MAX_ATTEMPTS: u32 = 12;
/// 自己让位之后的"冷静期"：这段时间内无论看到什么都不要再抢回来。
const RELEASE_GRACE: Duration = Duration::from_secs(5);
/// 刚连上之后的保护期：这段时间内不让位（链路/效果链还在建立）。
const HOLD_AFTER_CONNECT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FollowAction {
    None,
    /// 电脑闲下来了，把耳机让给手机。
    Release,
    /// 电脑在放音，把耳机连过来。
    Steal,
}

/// 「谁在放音就归谁」的决策（纯函数，便于测试）。
/// 允许去抢耳机吗？（`None` = 不知道，按允许处理，别把人卡死）
fn steal_allowed(buds_in_case: Option<bool>) -> bool {
    buds_in_case != Some(true)
}

/// 耳机是不是躺在合着的盒子里（装了没用）。
///
/// 盖着盒子、两只都没戴在耳朵上 —— 这时它们连着电脑纯属占坑: 手机用不了,
/// 还白白耗电。看到这种状态就放手。
fn parked_in_case(snap: &podctl::model::DeviceState) -> bool {
    snap.case_lid_open == Some(false) && !snap.in_ear.any_in_ear()
}

fn follow_action(
    st: &mut FollowState,
    playing: bool,
    connected: bool,
    now: Instant,
    release_after: Option<Duration>,
) -> FollowAction {
    if connected {
        st.connected_since.get_or_insert(now);
    } else {
        st.connected_since = None;
    }
    if playing {
        st.idle_since = None;
        st.playing = st.playing.saturating_add(1);
    } else {
        st.playing = 0;
        // 见过一次"没在放"之后才有资格抢：手动断开的当下如果电脑还在放歌，
        // 不该立刻又被抢回来。
        st.armed = true;
        st.attempts = 0;
        st.idle_since.get_or_insert(now);
    }
    if connected {
        // 默认 `release_after = None`：一直连着，不主动放手。手机要接的时候
        // 是它把链路拿走；我们只在电脑重新放音时把链路连回来。
        // 刚连上的头几秒别动: 链路和效果链还在建立, "在放音"可能短暂看不到。
        let settled_in = st
            .connected_since
            .is_none_or(|t| now.duration_since(t) >= HOLD_AFTER_CONNECT);
        if let Some(after) = release_after
            && !playing
            && settled_in
            && st.idle_since.is_some_and(|t| {
                // 设成 1 秒（或更小）= "一发现没声音就放手"。
                after <= Duration::from_secs(1) || now.duration_since(t) >= after
            })
        {
            st.idle_since = None;
            // 保持 armed: 这是"没人放音"的正常让位, 一旦恢复播放应当抢回;
            // 但先冷静几秒 —— 断链的瞬间 PipeWire 会把暂停的播放器短暂
            // uncork, 那个假信号会把刚交出去的耳机立刻抢回来。
            st.last_release = Some(now);
            return FollowAction::Release;
        }
        return FollowAction::None;
    }
    let settled = st
        .last_release
        .is_none_or(|t| now.duration_since(t) >= RELEASE_GRACE);
    // 冷静期外（链路早就断了 / 用户刚按下播放）第一拍就动手；冷静期内
    // 才要求连响 3 拍，用来滤掉让位瞬间的假信号。
    let required = if settled { 1 } else { STEAL_TICKS };
    if playing
        && st.armed
        && settled
        && st.playing >= required
        && st.attempts < MAX_ATTEMPTS
        && st
            .last_attempt
            .is_none_or(|t| now.duration_since(t) >= RETRY_EVERY)
    {
        st.last_attempt = Some(now);
        st.attempts += 1;
        return FollowAction::Steal;
    }
    FollowAction::None
}

#[derive(Default)]
struct AutoConnectState {
    last: Option<Instant>,
    suppress_until: Option<Instant>,
}

impl Daemon {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(EVENT_BUS_CAPACITY);
        Self {
            // Ear detection and the mic mode are ours to remember: the
            // Pro 2 keep them out of their settings dump, so `status`
            // would show nothing until podctl had set them itself.
            state: RwLock::new(DeviceState {
                settings: podctl::config::load().pod_settings(),
                ..DeviceState::default()
            }),
            events: tx,
            aap_stream: RwLock::new(None),
            last_resubscribe: Mutex::new(None),
            popup_listeners: AtomicUsize::new(0),
            media: media::Media::default(),
            link_wake: tokio::sync::Notify::new(),
            resync: tokio::sync::watch::Sender::new(0),
            eq_status: std::sync::Arc::new(std::sync::RwLock::new(podctl::eq::EqStatus::default())),
            eq: tokio::sync::Mutex::new(None),
            mic_tx: std::sync::Mutex::new(None),
            auto_connect: std::sync::Mutex::new(AutoConnectState::default()),
            follow: std::sync::Mutex::new(FollowState::default()),
            mic_state: std::sync::Arc::new(std::sync::RwLock::new(MicStatus::default())),
            battery_log: std::sync::Mutex::new(None),
            default_lost: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Connect on a case-open advertisement ("iCloud auto-pair"), at most one
    /// attempt per 20 s and never within the post-disconnect quiet window.
    pub fn request_autoconnect(self: &Arc<Self>) {
        if !podctl::config::load().autoconnect {
            return;
        }
        let now = Instant::now();
        {
            let mut st = match self.auto_connect.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if st.suppress_until.is_some_and(|t| now < t) {
                return;
            }
            if st
                .last
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(20))
            {
                return;
            }
            st.last = Some(now);
        }
        let d = Arc::clone(self);
        tokio::spawn(async move {
            let _ = link::bt_connect(&d).await;
        });
    }

    /// 关掉「跟着音频走」的抢连资格：要再看到一次电脑安静，才允许抢。
    pub fn disarm_follow(&self) {
        if let Ok(mut st) = self.follow.lock() {
            st.armed = false;
            st.playing = 0;
            st.attempts = 0;
        }
    }

    /// A manual disconnect should stick: no auto-reconnect for a while.
    pub fn suppress_autoconnect(&self, dur: Duration) {
        if let Ok(mut st) = self.auto_connect.lock() {
            st.suppress_until = Some(Instant::now() + dur);
        }
    }

    /// Hand the microphone supervisor's channel to the daemon.
    pub fn set_mic_tx(&self, tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
        if let Ok(mut g) = self.mic_tx.lock() {
            *g = Some(tx);
        }
    }

    /// Forward one incoming mic audio SDU to the supervisor (sync thread).
    pub fn push_mic_audio(&self, sdu: Vec<u8>) {
        if let Ok(g) = self.mic_tx.lock()
            && let Some(tx) = g.as_ref()
        {
            let _ = tx.try_send(sdu);
        }
    }

    /// Publish microphone status for `status` / the CLI.
    pub async fn set_mic_status(&self, status: &str, error: impl Into<String>) {
        let error = error.into();
        if let Ok(mut m) = self.mic_state.write() {
            if m.status == status && m.error == error {
                return;
            }
            m.status = status.to_string();
            m.error = error;
        }
    }

    /// Register a popup watcher for as long as the returned guard lives.
    pub fn attach_popup(self: &Arc<Self>) -> PopupGuard {
        self.popup_listeners.fetch_add(1, Ordering::Relaxed);
        PopupGuard(Arc::clone(self))
    }

    fn popup_attached(&self) -> bool {
        self.popup_listeners.load(Ordering::Relaxed) > 0
    }

    /// Called by the AAP runtime once the socket is open and the
    /// handshake/subscribe sequence has been written. Stored here so
    /// CLI-driven setters can write outgoing frames.
    pub async fn set_aap_stream(&self, stream: Option<std::sync::Arc<podctl::l2cap::L2capStream>>) {
        let linked = stream.is_some();
        *self.aap_stream.write().await = stream;
        let mut s = self.state.write().await;
        s.aap_linked = linked;
        Self::touch(&mut s);
    }

    /// Send a raw AAP frame to the device. Returns an error if the AAP
    /// socket isn't open (e.g. `AirPods` are disconnected).
    pub async fn aap_send(&self, frame: &[u8]) -> Result<(), String> {
        // The write goes out on a blocking thread, and the lock is let
        // go of first: a full send window — buds out of range, the link
        // on its way out — used to hold a runtime worker and the read
        // guard at once, so `set_aap_stream` waited for the write lock
        // and the whole daemon stood still.
        let stream = {
            let guard = self.aap_stream.read().await;
            match guard.as_ref() {
                Some(s) => Arc::clone(s),
                None => return Err("AAP socket not connected".into()),
            }
        };
        let frame = frame.to_vec();
        match tokio::task::spawn_blocking(move || stream.send(&frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("AAP write: {e}")),
            Err(e) => Err(format!("AAP write task: {e}")),
        }
    }

    /// Ask the `AirPods` to re-send their whole state dump.
    ///
    /// The device pushes battery and settings on change plus exactly once
    /// after a subscribe. Miss that one dump — a frame lost while the
    /// device was still setting up its profiles — and the daemon shows an
    /// empty battery for the rest of the session. Re-sending the same
    /// feature-flags + subscribe pair is the only way to ask again; the
    /// device answers with a fresh dump and the frames are idempotent.
    ///
    /// Unthrottled — the link watchdog paces its own calls. Request
    /// handlers go through `aap_resubscribe_throttled` instead.
    pub async fn aap_resubscribe(&self) -> Result<(), String> {
        self.aap_send(aap::SET_FEATURES_PRO2).await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.aap_send(aap::SUBSCRIBE_NOTIFICATIONS).await
    }

    /// `aap_resubscribe` behind the cooldown. Returns whether it ran.
    async fn aap_resubscribe_throttled(&self) -> bool {
        {
            let mut last = match self.last_resubscribe.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if last.is_some_and(|t| t.elapsed() < RESUBSCRIBE_COOLDOWN) {
                return false;
            }
            *last = Some(Instant::now());
        }
        match self.aap_resubscribe().await {
            Ok(()) => true,
            Err(e) => {
                debug!(error = %e, "re-subscribe failed");
                false
            }
        }
    }

    /// Snapshot for `status` / `battery`. When the link is up but no
    /// battery level has ever arrived, nudge the device once and give it
    /// a moment to answer rather than handing back three em-dashes.
    async fn snapshot_fresh(&self) -> DeviceState {
        let snap = self.snapshot().await;
        if !snap.connected || snap.battery.any_known() {
            return snap;
        }
        if !self.aap_resubscribe_throttled().await {
            return snap;
        }
        let deadline = Instant::now() + BATTERY_WAIT;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if self.state.read().await.battery.any_known() {
                break;
            }
        }
        self.snapshot().await
    }

    /// Send an AAP `09 00 [id] [val] 00 00 00` setting-write frame.
    /// Send a `0x09` setting frame, then reflect it in cached state
    /// optimistically (the device only re-reports these in the post-
    /// subscribe dump, not on change — same class as the `set_conv` bug).
    async fn aap_setting(
        &self,
        id: u8,
        value: u8,
        apply: impl FnOnce(&mut podctl::PodSettings),
    ) -> Response {
        let frame = podctl::aap::write_setting(id, value).encode();
        if let Err(e) = self.aap_send(&frame).await {
            return Response::err(e);
        }
        {
            let mut s = self.state.write().await;
            apply(&mut s.settings);
            Self::touch(&mut s);
        }
        let _ = self.events.send(Event::SettingsChanged);
        Response::ok_done()
    }

    async fn set_one_bud_anc(&self, on: bool) -> Response {
        self.aap_setting(
            podctl::aap::setting::ONE_BUD_ANC,
            podctl::aap::wire::switch_byte(on),
            |s| {
                s.one_bud_anc = Some(on);
            },
        )
        .await
    }

    async fn set_volume_swipe(&self, on: bool) -> Response {
        self.aap_setting(
            podctl::aap::setting::VOLUME_SWIPE,
            podctl::aap::wire::switch_byte(on),
            |s| {
                s.volume_swipe = Some(on);
            },
        )
        .await
    }

    async fn set_chime_volume(&self, level: u8) -> Response {
        self.aap_setting(podctl::aap::setting::CHIME_VOLUME, level, |s| {
            s.chime_volume = Some(level);
        })
        .await
    }

    async fn set_auto_anc_level(&self, level: u8) -> Response {
        self.aap_setting(podctl::aap::setting::AUTO_ANC_LEVEL, level, |s| {
            s.auto_anc_level = Some(level);
        })
        .await
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn subscribe_resync(&self) -> tokio::sync::watch::Receiver<u64> {
        self.resync.subscribe()
    }

    pub fn resync(&self) {
        self.resync.send_modify(|n| *n += 1);
    }

    pub async fn snapshot(&self) -> DeviceState {
        let mut s = self.state.read().await.clone();
        let eq = self
            .eq_status
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        s.eq_preset = eq.preset;
        s.eq_status = eq.status;
        s.eq_backend = eq.backend;
        s.eq_error = eq.error;
        let mic = self
            .mic_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        s.mic_status = mic.status;
        s.mic_error = mic.error;
        self.reassert_chain_default(&s).await;
        let cfg = podctl::config::load();
        s.mic_source_enabled = cfg.mic_source;
        s.crossfeed = cfg.crossfeed;
        s.crossfeed_strength = cfg.crossfeed_strength;
        s.balance = cfg.balance;
        s.mono = cfg.mono;
        s.volume_limit = cfg.volume_limit;
        s
    }

    /// Start the EQ manager and apply the preset saved in the config.
    pub async fn eq_init(self: &Arc<Self>) {
        let cfg = podctl::config::load();
        let mut mgr = podctl::eq::EqManager::new(
            std::sync::Arc::clone(&self.eq_status),
            cfg.eq_backend,
            cfg.effects(),
        )
        .await;
        if !cfg.eq_preset.is_empty()
            && let Ok((preset, _)) = podctl::eq::EqPreset::load(&cfg.eq_preset)
        {
            mgr.select(Some(preset)).await;
        }
        *self.eq.lock().await = Some(mgr);
    }

    /// Tell the EQ whether the `AirPods`' audio link is up (Some) or gone.
    pub async fn eq_set_device(&self, address: Option<String>) {
        if let Some(mgr) = self.eq.lock().await.as_mut() {
            mgr.set_device(address).await;
        }
    }

    /// Select a preset (None = off). Persists the choice.
    pub async fn eq_select(&self, preset: Option<podctl::eq::EqPreset>) -> Result<(), String> {
        let id = preset.as_ref().map(|p| p.id.clone()).unwrap_or_default();
        let mut guard = self.eq.lock().await;
        let Some(mgr) = guard.as_mut() else {
            return Err("EQ is still starting up".into());
        };
        mgr.select(preset).await;
        // Tell the panel: it only re-reads the state on this event, so without
        // it the menu kept the previous preset ticked after a switch.
        let _ = self.events.send(Event::SettingsChanged);
        podctl::config::set_eq_preset(&id).map_err(|e| e.to_string())
    }

    async fn set_effects(
        &self,
        crossfeed: bool,
        crossfeed_strength: u8,
        balance: i8,
        mono: bool,
    ) -> Response {
        let effects = podctl::eq::Effects {
            crossfeed,
            crossfeed_strength,
            balance,
            mono,
        };
        if let Some(mgr) = self.eq.lock().await.as_mut() {
            mgr.set_effects(effects).await;
        }
        let _ = podctl::config::set_crossfeed(crossfeed);
        let _ = podctl::config::set_crossfeed_strength(crossfeed_strength);
        let _ = podctl::config::set_balance(balance);
        let _ = podctl::config::set_mono(mono);
        Response::ok_done()
    }

    /// Keep the effects chains honest: the surround chain up while it is
    /// configured on, and both of them aimed at the sink that exists now.
    pub async fn audio_keeper(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let snap = self.snapshot().await;
            if !snap.connected {
                continue;
            }
            // Volume keys on the default sink land on the chain while the EQ
            // runs; fold that drop onto the buds and put the chain back to
            // unity, or the level would change twice over.
            if let Some(addr) = snap.address.clone() {
                let a = addr.clone();
                if let Ok(Some(pct)) =
                    tokio::task::spawn_blocking(move || podctl::audio::fold_chain_volume(&a)).await
                {
                    let _ = podctl::config::set_volume(pct);
                    let mut st = self.state.write().await;
                    st.audio.volume_percent = Some(pct);
                    Daemon::touch(&mut st);
                }
            }
            // The chain bakes the buds' node name into its config and sets
            // `node.dont-fallback`, so after a reconnect renamed that node the
            // chain goes silent for good rather than rerouting.
            let preset = self
                .eq_status
                .read()
                .map(|s| s.preset.clone())
                .unwrap_or_default();
            if !preset.is_empty() {
                let stale = matches!(
                    (podctl::eq::chain_target(), podctl::audio::buds_sink_name()),
                    (Some(target), Some(buds)) if target != buds
                );
                if stale {
                    info!("EQ chain targets a sink that no longer exists; rebuilding");
                    let _ = self.eq_apply_id(&preset).await;
                }
            }
            if !podctl::config::load().surround {
                continue;
            }
            if podctl::surround::is_running() {
                // Also follows the chain sink to its next generation.
                match tokio::task::spawn_blocking(podctl::surround::retarget).await {
                    Ok(Ok(Some(target))) => info!("virtual surround re-pointed at {target}"),
                    Ok(_) => {}
                    Err(e) => debug!("surround keeper: {e}"),
                }
                continue;
            }
            match tokio::task::spawn_blocking(podctl::surround::enable).await {
                Ok(Ok(msg)) => info!("{msg}"),
                Ok(Err(e)) => debug!("surround keeper: {e}"),
                Err(e) => debug!("surround keeper task: {e}"),
            }
        }
    }

    /// 谁在放音，就把耳机连给谁。
    ///
    /// AirPods 一次只连一台设备，没有真正的多点连接：手机开始放音时我们
    /// 无从得知，但可以让**电脑**在自己不出声时松开手，手机就能接过去；
    /// 反过来电脑一开始出声，就把耳机从手机手里抢回来。
    pub async fn audio_follow_keeper(self: Arc<Self>) {
        const TICK: Duration = Duration::from_secs(1);

        loop {
            tokio::time::sleep(TICK).await;
            let cfg = podctl::config::load();
            if !cfg.follow_audio {
                continue;
            }
            // 完全没有声音 → 很快让位；播放器开着只是暂停 → 等久一点。
            let any_streams = tokio::task::spawn_blocking(podctl::audio::has_any_streams)
                .await
                .unwrap_or(true);
            let secs = if any_streams {
                cfg.paused_release_secs
            } else {
                cfg.idle_release_secs
            };
            let release_after = (secs > 0).then(|| Duration::from_secs(secs));
            let snap = self.snapshot().await;
            // 适配器的 Trusted 一开着, 它看到耳机就自己连回来 —— 手机抢不到
            // 的就是它。跟随音频模式下由我们决定连接, 所以把它按下去。
            if !cfg.autoconnect && snap.bluetooth.trusted {
                info!("清掉 BlueZ 的 Trusted: 抢连由 podctl 自己负责");
                link::drop_trust(&self).await;
            }
            if snap.address.is_none() {
                continue;
            }
            let connected = snap.connected;
            // 一律看"有没有未暂停的用户播放流"。
            //
            // 不能用 bluez sink 的 RUNNING 状态: 接了 EQ 链路之后那个 sink
            // 很多时候压根不出现(pactl 里查无此项), 于是"音乐一直在放"也会
            // 被判成安静 —— 结果就是连上 2 秒又让位, 来回拉锯。
            let playing = tokio::task::spawn_blocking(podctl::audio::local_playback_running)
                .await
                .unwrap_or(false);

            let (act, attempts_now) = {
                let mut st = match self.follow.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let mut act =
                    follow_action(&mut st, playing, connected, Instant::now(), release_after);
                if act == FollowAction::Steal && !steal_allowed(snap.buds_in_case) {
                    act = FollowAction::None;
                }
                // 躺在合着的盒子里的耳机: 放手, 别占着坑。
                if act == FollowAction::None
                    && connected
                    && parked_in_case(&snap)
                    && st
                        .connected_since
                        .is_none_or(|t| t.elapsed() >= HOLD_AFTER_CONNECT)
                {
                    act = FollowAction::Release;
                    st.last_release = Some(Instant::now());
                }
                (act, st.attempts)
            };

            match act {
                FollowAction::Release => {
                    info!("电脑已空闲, 把耳机让给手机");
                    link::release_for_other_device(&self).await;
                }
                FollowAction::Steal => {
                    info!(attempt = attempts_now, "电脑在放音, 把耳机从手机那边连过来");
                    // 连接可能被 BlueZ 的 paging 拖十几秒, 不能卡住这个循环
                    // (否则让位判断也跟着停摆)。
                    let d = Arc::clone(&self);
                    tokio::spawn(async move {
                        link::restore_trust(&d).await;
                        let _ = link::bt_connect(&d).await;
                    });
                }
                FollowAction::None => {}
            }
        }
    }

    /// Put the chain back as the default sink when a transient (a dropped AAP
    /// session, a profile renegotiation) made WirePlumber fall back to the
    /// local speakers — otherwise the user's audio silently plays there.
    /// Only done once per fallback, so picking another output by hand wins.
    async fn reassert_chain_default(&self, s: &podctl::DeviceState) {
        use std::sync::atomic::Ordering;
        if !s.connected {
            self.default_lost.store(false, Ordering::Relaxed);
            return;
        }
        let Some(chain) = podctl::audio::chain_sink_name() else {
            return;
        };
        let Ok(default) = podctl::audio::default_sink_name() else {
            return;
        };
        if default == chain || podctl::audio::is_chain_sink(&default) {
            self.default_lost.store(false, Ordering::Relaxed);
            return;
        }
        if default.starts_with("bluez_output") || self.default_lost.swap(true, Ordering::Relaxed) {
            return;
        }
        warn!(default = %default, chain = %chain, "routing fell back to a local sink — restoring the chain");
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(sink) = podctl::audio::sink_by_name(&chain) {
                let _ = podctl::audio::set_default(&sink);
            }
        })
        .await;
    }

    /// Current EQ info for the CLI.
    pub async fn eq_info(&self) -> podctl::EqInfo {
        let st = self
            .eq_status
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        podctl::EqInfo {
            preset: st.preset,
            status: st.status,
            backend: st.backend,
            error: st.error,
        }
    }

    /// Apply a preset id ("" / "off" turns EQ off).
    pub async fn eq_apply_id(&self, id: &str) -> Result<(), String> {
        let id = id.trim();
        if id.is_empty() || id.eq_ignore_ascii_case("off") {
            return self.eq_select(None).await;
        }
        match podctl::eq::EqPreset::load(id) {
            Ok((preset, _)) => self.eq_select(Some(preset)).await,
            Err(e) => Err(e.to_string()),
        }
    }

    /// Import an `AutoEQ` / Equalizer APO file and optionally apply it.
    pub async fn eq_import(
        &self,
        path: &str,
        name: Option<&str>,
        apply: bool,
    ) -> Result<String, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        let id = podctl::eq::preset::import_text(&text, name)?;
        if apply {
            self.eq_apply_id(&id).await?;
        }
        Ok(id)
    }

    /// Stop the EQ and undo its routing changes (daemon shutdown).
    pub async fn eq_shutdown(&self) {
        if let Some(mgr) = self.eq.lock().await.as_mut() {
            mgr.shutdown().await;
        }
    }

    /// Apply `f` to the cached battery and return the updated value.
    /// Touches `updated_at`. Used by the AAP loop.
    pub async fn update_battery<F: FnOnce(&mut podctl::Battery)>(&self, f: F) -> podctl::Battery {
        let mut s = self.state.write().await;
        let before = (s.battery.left, s.battery.right, s.battery.case);
        f(&mut s.battery);
        if s.battery.any_known() {
            s.battery_at = Some(link::now_secs());
        }
        Self::touch(&mut s);
        let after = (s.battery.left, s.battery.right, s.battery.case);
        let out = s.battery;
        drop(s);
        if before != after
            && let Ok(mut g) = self.battery_log.lock()
            && g.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(60))
        {
            *g = Some(Instant::now());
            let _ = podctl::history::record(after.0, after.1, after.2);
        }
        out
    }

    pub async fn add_model_number(&self, number: String) {
        let mut s = self.state.write().await;
        if !s.info.model_numbers.contains(&number) {
            s.info.model_numbers.push(number);
            s.info.model_numbers.sort();
            Self::touch(&mut s);
        }
    }

    /// Returns the previous state, or `None` when the device only
    /// repeated what we already hold.
    pub async fn set_in_ear(&self, in_ear: podctl::InEar) -> Option<podctl::InEar> {
        let mut s = self.state.write().await;
        if s.in_ear == in_ear {
            return None;
        }
        let prev = std::mem::replace(&mut s.in_ear, in_ear);
        Self::touch(&mut s);
        Some(prev)
    }

    /// 记录"两只耳机是否都还在盒子里"（来自 BLE 广播）。
    pub async fn update_buds_in_case(&self, in_case: bool) {
        let mut s = self.state.write().await;
        if s.buds_in_case == Some(in_case) {
            return;
        }
        s.buds_in_case = Some(in_case);
        Self::touch(&mut s);
    }

    /// Record lid state. Returns `Some(open)` only on an edge so callers
    /// emit one event per transition. The trigger itself is a heuristic
    /// (case-battery visibility) until a real lid opcode is captured.
    pub async fn update_case_lid(&self, open: bool) -> Option<bool> {
        let mut s = self.state.write().await;
        let prev = s.case_lid_open.replace(open);
        if prev == Some(open) {
            return None;
        }
        Self::touch(&mut s);
        // After a (re)connect the lid is unknown; "closed" is then no
        // edge, and announcing it would hide the bubble the connect
        // just opened.
        (open || prev.is_some()).then_some(open)
    }

    /// Apply `f` to the cached settings; touches the timestamp and returns
    /// true only if the closure reports an actual change. Used to suppress
    /// duplicate echo notifications from the device.
    pub async fn update_settings_if_changed<F: FnOnce(&mut podctl::PodSettings) -> bool>(
        &self,
        f: F,
    ) -> bool {
        let mut s = self.state.write().await;
        let changed = f(&mut s.settings);
        if changed {
            Self::touch(&mut s);
        }
        changed
    }

    pub fn broadcast_event(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    /// Run the BT-link loop: poll `BlueZ` + `PipeWire` and supervise the AAP channel.
    pub async fn link_loop(self: Arc<Self>) {
        link::run(self).await;
    }

    /// Listen on the per-user Unix socket and handle CLI requests.
    pub async fn serve(self: Arc<Self>) -> anyhow::Result<()> {
        server::serve(self).await
    }

    /// Bump `updated_at` to now. Called by every state mutation so the CLI
    /// can show staleness.
    fn touch(state: &mut DeviceState) {
        state.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
    }

    /// Top-level request handler. Returns a Response for short-lived
    /// (one-shot) requests; `Watch` is handled separately in the server
    /// because it's a long-lived stream.
    pub async fn handle(&self, req: Request) -> Response {
        debug!(?req, "request");
        match req {
            Request::Status => Response::ok_state(self.snapshot_fresh().await),
            Request::Battery => Response::ok_state(self.snapshot_fresh().await),
            Request::Ping => Response::ok_pong(),
            Request::Hello => Response::ok_hello(self.state.read().await.address.clone()),

            Request::SetMode { mode } => self.set_mode(mode).await,
            Request::SetConv { conv } => self.set_conv(conv).await,
            Request::SetSpatial { mode } => self.set_spatial(mode).await,

            Request::SetEarDetection { on } => self.set_ear_detection(on).await,
            Request::SetMic { mic } => self.set_mic(mic).await,
            Request::SetLoudReduction { on } => self.set_loud(on).await,
            Request::SetPressAction { side, action } => self.set_press(side, action).await,
            Request::SetToneOnPress { on } => self.set_tone(on).await,
            Request::Rename { name } => self.rename(name).await,

            Request::Connect => link::bt_connect(self).await,
            Request::Disconnect => link::bt_disconnect(self).await,
            Request::Pair { address, yes } => link::bt_pair(self, address.clone(), yes).await,
            Request::Unpair => link::bt_unpair(self).await,
            Request::List => link::bt_list().await,
            Request::SetAutoConnect { on } => link::bt_set_trusted(self, on).await,
            Request::SetFollowAudio { on } => match podctl::config::set_follow_audio(on) {
                Ok(()) => Response::ok_done(),
                Err(e) => Response::err_code(ErrorCode::Internal, format!("{e}")),
            },

            Request::SetVolume { percent } => audio_set_volume(self, percent).await,
            Request::SetMuted { muted } => audio_set_muted(self, muted).await,
            Request::SetProfile { profile } => audio_set_profile(self, profile).await,
            Request::SetCodec { codec } => audio_set_codec(self, codec).await,
            Request::MakeDefaultSink => audio_make_default(self).await,
            Request::SetLatencyOffset { ms } => audio_set_latency(self, ms).await,

            Request::SetOneBudAnc { on } => self.set_one_bud_anc(on).await,
            Request::SetVolumeSwipe { on } => self.set_volume_swipe(on).await,
            Request::SetChimeVolume { level } => self.set_chime_volume(level).await,
            Request::SetAutoAncLevel { level } => self.set_auto_anc_level(level).await,

            Request::DebugEmitCaseLid { open } => {
                self.state.write().await.case_lid_open = Some(open);
                self.broadcast_event(Event::CaseLid { open });
                Response::ok_done()
            }
            Request::ShowPopup => {
                // Nobody draws the bubble but podctl-popup. Answering
                // `ok` with the service down made both the tray click and
                // `podctl popup` silent no-ops.
                if self.popup_attached() {
                    self.broadcast_event(Event::ShowPopup);
                    Response::ok_done()
                } else {
                    Response::err(NO_POPUP)
                }
            }

            Request::SetEffects {
                crossfeed,
                crossfeed_strength,
                balance,
                mono,
            } => {
                self.set_effects(crossfeed, crossfeed_strength, balance, mono)
                    .await
            }

            Request::EqGet => Response::Eq(self.eq_info().await),
            Request::EqList => Response::EqPresets(
                podctl::eq::EqPreset::list()
                    .into_iter()
                    .map(|(p, _)| p.id)
                    .collect(),
            ),
            Request::EqSet { preset } => match self.eq_apply_id(&preset).await {
                Ok(()) => Response::ok_done(),
                Err(e) => Response::err(e),
            },
            Request::EqImport { path, name, apply } => {
                match self.eq_import(&path, name.as_deref(), apply).await {
                    Ok(id) => Response::ok_pending(format!("imported preset '{id}'")),
                    Err(e) => Response::err(e),
                }
            }

            Request::Watch { .. } => {
                Response::err("watch is a streaming request — handled separately")
            }
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_caps(
        caps: &Capabilities,
        want: impl Fn(&Capabilities) -> bool,
        feature: &str,
    ) -> Result<(), Response> {
        if !want(caps) {
            return Err(Response::err_code(
                ErrorCode::Unsupported,
                format!("{feature} is not supported on {}", caps.model.label()),
            ));
        }
        Ok(())
    }

    async fn set_mode(&self, mode: Mode) -> Response {
        let caps = self.state.read().await.capabilities;
        let supported = match mode {
            Mode::Off => caps.has_anc || caps.has_transparency,
            Mode::NoiseCancellation => caps.has_anc,
            Mode::Transparency => caps.has_transparency,
            Mode::Adaptive => caps.has_adaptive,
        };
        if !supported {
            return Response::err_code(
                ErrorCode::Unsupported,
                format!("{mode} is not supported on {}", caps.model.label()),
            );
        }
        let frame = podctl::aap::set_noise_control(mode).encode();
        if let Err(e) = self.aap_send(&frame).await {
            return Response::err(e);
        }
        // The device's own settings notification (0x09 0d) will land via
        // the AAP loop and update state.settings.mode + emit Event::Mode.
        Response::ok_done()
    }

    async fn set_conv(&self, conv: ConvAwareness) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_conv_awareness,
            "conversation awareness",
        ) {
            return r;
        }
        let frame = podctl::aap::set_conv_awareness(conv == ConvAwareness::On).encode();
        if let Err(e) = self.aap_send(&frame).await {
            return Response::err(e);
        }
        // Unlike noise-control, the AirPods send no live 0x09/0x28 echo
        // when Conversational Awareness is toggled by command — the new
        // value only arrives in the settings dump after a reconnect. So
        // reflect it optimistically; a later echo is idempotent here.
        let changed = self
            .update_settings_if_changed(|s| {
                let prev = s.conv_awareness;
                s.conv_awareness = Some(conv);
                prev != Some(conv)
            })
            .await;
        if changed {
            self.broadcast_event(Event::ConvAwareness { conv });
        }
        Response::ok_done()
    }

    async fn set_spatial(&self, mode: podctl::SpatialAudio) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_spatial_audio,
            "spatial audio",
        ) {
            return r;
        }
        let _ = mode;
        Response::err_code(ErrorCode::NotImplemented, NOT_IMPL)
    }

    async fn set_ear_detection(&self, on: bool) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_ear_detection_setting,
            "ear detection",
        ) {
            return r;
        }
        let frame = podctl::aap::set_ear_detection(on).encode();
        if let Err(e) = self.aap_send(&frame).await {
            return Response::err(e);
        }
        // The switch also gates podctl's own auto-pause, and the buds
        // never report it back (not even in the settings dump the Pro 2
        // send after subscribing), so it is ours to keep.
        if let Err(e) = podctl::config::set_ear_detection(on) {
            return Response::err(format!("could not write the settings file: {e}"));
        }
        {
            let mut s = self.state.write().await;
            s.settings.ear_detection = Some(on);
            Self::touch(&mut s);
        }
        let _ = self.events.send(Event::SettingsChanged);
        Response::ok_done()
    }

    async fn set_mic(&self, mic: podctl::MicSelection) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_mic_selection,
            "mic selection",
        ) {
            return r;
        }
        let frame = podctl::aap::set_mic_mode(mic).encode();
        if let Err(e) = self.aap_send(&frame).await {
            return Response::err(e);
        }
        if let Err(e) = podctl::config::set_mic(mic) {
            return Response::err(format!("could not write the settings file: {e}"));
        }
        {
            let mut s = self.state.write().await;
            s.settings.mic_selection = Some(mic);
            Self::touch(&mut s);
        }
        let _ = self.events.send(Event::SettingsChanged);
        Response::ok_done()
    }

    async fn set_loud(&self, on: bool) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_loud_sound_reduction,
            "loud-sound reduction",
        ) {
            return r;
        }
        let _ = on;
        Response::err_code(ErrorCode::NotImplemented, NOT_IMPL)
    }

    async fn set_press(&self, side: PressSide, action: PressAction) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_press_and_hold,
            "press-and-hold mapping",
        ) {
            return r;
        }
        let _ = (side, action);
        Response::err_code(ErrorCode::NotImplemented, NOT_IMPL)
    }

    async fn set_tone(&self, on: bool) -> Response {
        if let Err(r) = Self::require_caps(
            &self.state.read().await.capabilities,
            |c| c.has_tone_on_press,
            "press tone",
        ) {
            return r;
        }
        let _ = on;
        Response::err_code(ErrorCode::NotImplemented, NOT_IMPL)
    }

    async fn rename(&self, name: String) -> Response {
        if name.trim().is_empty() {
            return Response::err("name cannot be empty");
        }
        if name.len() > 64 {
            return Response::err("name too long (max 64 bytes UTF-8)");
        }
        // What BlueZ stores is what the tray, the popup and every
        // terminal will print later.
        let name = podctl::model::sanitize_display_name(&name);
        if name.is_empty() {
            return Response::err("name has nothing printable in it");
        }
        let addr = {
            let state = self.state.read().await;
            state.address.clone()
        };
        let Some(addr) = addr else {
            return Response::err("no AirPods address known yet — try 'podctl status' first");
        };
        let name_for_task = name.clone();
        let res =
            tokio::task::spawn_blocking(move || podctl::bluez::set_alias(&addr, &name_for_task))
                .await;
        match res {
            Ok(Ok(())) => {
                let mut state = self.state.write().await;
                state.settings.custom_name = Some(name.clone());
                state.name = Some(name);
                Self::touch(&mut state);
                Response::ok_done()
            }
            Ok(Err(e)) => audio_err(e.to_string()),
            Err(e) => Response::err_code(ErrorCode::Internal, format!("rename task: {e}")),
        }
    }
    /// Undo a volume this session lowered for speech — on the way out,
    /// so a duck never outlives the daemon.
    pub async fn undo_duck(&self) {
        self.media.reset().await;
    }

    /// Undo one that an earlier session left behind.
    pub async fn recover_duck(&self) {
        self.media.recover_duck().await;
    }
}

// Audio handlers wrap the sync `podctl::audio` helpers on a blocking task
// and update cached state on success.

/// Every audio helper needs the address of the buds: without one, the
/// sink of the first Bluetooth device on the system would be taken for
/// theirs.
const NO_ADDRESS: &str = "no AirPods address known — none paired, or not seen yet";

/// An audio error, with the kind read off its message: `pactl` missing
/// or failing is not the same as `AirPods` that are not connected.
fn audio_err(message: String) -> Response {
    Response::err_code(podctl::audio::error_code_for(&message), message)
}

async fn audio_address(d: &Daemon) -> Option<String> {
    d.state.read().await.address.clone()
}

async fn audio_set_volume(d: &Daemon, percent: u8) -> Response {
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    // Hearing protection: never go above the configured cap.
    let limit = podctl::config::load().volume_limit;
    let percent = if limit > 0 {
        percent.min(limit)
    } else {
        percent
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let _ = podctl::config::set_volume(percent);
        podctl::audio::set_volume_pair(&addr, percent)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.volume_percent = Some(percent);
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

async fn audio_set_muted(d: &Daemon, muted: bool) -> Response {
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        podctl::audio::set_mute_pair(&addr, muted)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.muted = muted;
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

async fn audio_set_profile(d: &Daemon, profile: podctl::Profile) -> Response {
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let card = podctl::audio::card_for(&addr)
            .ok_or_else(|| anyhow::anyhow!(podctl::audio::nothing_to_act_on("card")))?;
        podctl::audio::set_profile(&card, profile)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.profile = Some(profile);
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

async fn audio_set_codec(d: &Daemon, codec: String) -> Response {
    let codec_for_task = codec.clone();
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let card = podctl::audio::card_for(&addr)
            .ok_or_else(|| anyhow::anyhow!(podctl::audio::nothing_to_act_on("card")))?;
        podctl::audio::set_codec(&card, &codec_for_task)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.codec = Some(codec);
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

async fn audio_make_default(d: &Daemon) -> Response {
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let sink = podctl::audio::sink_for(&addr)
            .ok_or_else(|| anyhow::anyhow!(podctl::audio::nothing_to_act_on("audio sink")))?;
        podctl::audio::set_default(&sink)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.is_default_sink = true;
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

async fn audio_set_latency(d: &Daemon, ms: i32) -> Response {
    let Some(addr) = audio_address(d).await else {
        return Response::err(NO_ADDRESS);
    };
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let card = podctl::audio::card_for(&addr)
            .ok_or_else(|| anyhow::anyhow!(podctl::audio::nothing_to_act_on("card")))?;
        podctl::audio::set_latency_offset(&card, ms)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            let mut s = d.state.write().await;
            s.audio.latency_offset_ms = ms;
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => audio_err(e.to_string()),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("audio task: {e}")),
    }
}

#[cfg(test)]
mod follow_tests {
    use super::{FollowAction, FollowState, follow_action, parked_in_case, steal_allowed};
    use std::time::{Duration, Instant};

    /// 走一拍：`at` 是相对于基准时刻的秒数。默认 `release_after = None`
    /// （也就是"一直连着，不主动断开"）。
    fn step(
        st: &mut FollowState,
        base: Instant,
        secs: u64,
        playing: bool,
        connected: bool,
    ) -> FollowAction {
        follow_action(
            st,
            playing,
            connected,
            base + Duration::from_secs(secs),
            None,
        )
    }

    /// 同上，但允许主动放手。
    fn step_with_release(
        st: &mut FollowState,
        base: Instant,
        secs: u64,
        playing: bool,
        connected: bool,
        release: Duration,
    ) -> FollowAction {
        follow_action(
            st,
            playing,
            connected,
            base + Duration::from_secs(secs),
            Some(release),
        )
    }

    #[test]
    fn without_idle_release_the_link_is_never_dropped_on_the_pcs_own_volition() {
        // 用户要的行为：一直连着。电脑安静再久也不放手。
        let base = Instant::now();
        let mut st = FollowState::default();
        for secs in 0..600 {
            assert_eq!(
                step(&mut st, base, secs, secs.is_multiple_of(7), true),
                FollowAction::None,
                "默认不该主动断开（第 {secs} 秒）"
            );
        }
    }

    #[test]
    fn the_adapter_is_not_left_to_snatch_the_buds_back() {
        // Trusted 开着时 BlueZ 一看到耳机就连回来, 手机那边永远抢不到。
        // 跟随音频模式下连接由 podctl 决定, 所以默认关掉它。
        assert!(!podctl::config::Config::default().autoconnect);
        assert!(podctl::config::Config::default().follow_audio);
    }

    #[test]
    fn the_default_config_releases_only_after_a_real_silence() {
        // 电脑 → 手机只能靠电脑放手（手机抢不走），所以"完全没声音"8 秒后
        // 让位；播放器只是暂停也只等 3 秒 —— 用户要的就是"切得快"。
        let cfg = podctl::config::Config::default();
        assert_eq!(cfg.idle_release_secs, 1);
        assert_eq!(cfg.paused_release_secs, 2);
        assert!(
            cfg.paused_release_secs > cfg.idle_release_secs,
            "暂停要比彻底安静宽容得多"
        );
    }

    #[test]
    fn idle_release_happens_only_when_the_seconds_are_configured() {
        let base = Instant::now();
        let mut st = FollowState::default();
        step_with_release(&mut st, base, 0, true, true, Duration::from_secs(30));
        assert_eq!(
            step_with_release(&mut st, base, 10, false, true, Duration::from_secs(30)),
            FollowAction::None,
            "安静 10 秒还不到设定值"
        );
        assert_eq!(
            step_with_release(&mut st, base, 41, false, true, Duration::from_secs(30)),
            FollowAction::Release,
            "安静满 30 秒才让出去"
        );
    }

    #[test]
    fn once_the_phone_has_taken_the_link_the_pc_takes_it_back_when_it_plays() {
        // 手机把耳机拿走了（链路断开），电脑开始放音 → 连回来。
        let base = Instant::now();
        let mut st = FollowState::default();
        step(&mut st, base, 0, false, false);
        // 冷静期之外（链路早就断了）第一拍就动手 —— 手机那边一放完, 我们
        // 这边最迟 1 秒就开始连。
        assert_eq!(step(&mut st, base, 1, true, false), FollowAction::Steal);
    }

    #[test]
    fn resuming_after_the_cool_down_takes_the_buds_back() {
        // 自己让位之后保持抢连资格（不用再等一次"安静"），过了冷静期就能
        // 在连续 3 拍内抢回来。
        let base = Instant::now();
        let mut st = FollowState::default();
        step_with_release(&mut st, base, 0, true, true, Duration::from_secs(3));
        assert_eq!(
            step_with_release(&mut st, base, 4, false, true, Duration::from_secs(3)),
            FollowAction::None,
            "安静第一拍只启动计时"
        );
        assert_eq!(
            step_with_release(&mut st, base, 8, false, true, Duration::from_secs(3)),
            FollowAction::Release
        );
        // 冷静期（5 秒）结束后恢复播放：第一拍就抢
        assert_eq!(step(&mut st, base, 14, true, false), FollowAction::Steal);
    }

    #[test]
    fn right_after_handing_off_the_pc_keeps_its_hands_off_for_a_moment() {
        // 断链瞬间 PipeWire 会把暂停的播放器 uncork 一两秒, 我们自己还会放
        // 一声"已断开"的提示音 —— 这些都算假信号, 冷静期内一律不抢。
        let base = Instant::now();
        let mut st = FollowState::default();
        // 连上(t=0) → 保护期 8 秒内不让位
        for t in 0..8 {
            assert_eq!(
                step_with_release(&mut st, base, t, false, true, Duration::from_secs(1)),
                FollowAction::None,
                "刚连上的保护期内不让位 ({t}s)"
            );
        }
        assert_eq!(
            step_with_release(&mut st, base, 9, false, true, Duration::from_secs(1)),
            FollowAction::Release
        );
        // 让位后 5 秒冷静期内, 全是假信号也不抢
        for t in 10..=13 {
            assert_eq!(
                step(&mut st, base, t, true, false),
                FollowAction::None,
                "冷静期内不能抢 ({t}s)"
            );
        }
        // 冷静期过后, 只要真的还在放, 立刻抢
        assert_eq!(step(&mut st, base, 15, true, false), FollowAction::Steal);
    }

    #[test]
    fn a_link_that_sits_in_a_closed_case_is_given_up() {
        use podctl::model::{DeviceState, EarStatus, InEar};
        // 盖子关着 + 两只都没戴 → 装着没用
        let mut snap = DeviceState {
            case_lid_open: Some(false),
            in_ear: InEar {
                primary: EarStatus::OutOfEar,
                secondary: EarStatus::Unknown,
            },
            ..DeviceState::default()
        };
        assert!(parked_in_case(&snap), "盒子里躺着就该放手");

        // 戴在耳朵上（盖子关着很正常）→ 不能放手
        snap.in_ear.primary = EarStatus::InEar;
        assert!(!parked_in_case(&snap), "戴着的时候不许放手");

        // 盖子开着 → 可能在用, 不动
        snap.in_ear.primary = EarStatus::OutOfEar;
        snap.case_lid_open = Some(true);
        assert!(!parked_in_case(&snap), "盖开着先不动");

        // 不知道盖子状态 → 不动
        snap.case_lid_open = None;
        assert!(!parked_in_case(&snap), "状态未知不贸然放手");
    }

    #[test]
    fn buds_lying_in_a_closed_case_are_left_alone() {
        // 用户反馈: 耳机没打开（还在盒子里）就被自动连上了。
        assert!(!steal_allowed(Some(true)), "在盒子里就不许抢");
        assert!(steal_allowed(Some(false)), "拿出来了才能连");
        assert!(steal_allowed(None), "状态未知时按允许处理");
    }

    #[test]
    fn a_quiet_pc_does_not_fight_over_the_link() {
        // 耳机被手机拿走、电脑根本没在放音 → 一直不抢。
        let base = Instant::now();
        let mut st = FollowState::default();
        for secs in 0..300 {
            assert_eq!(step(&mut st, base, secs, false, false), FollowAction::None);
        }
    }

    #[test]
    fn a_manual_disconnect_is_not_undone_by_music_that_never_stopped() {
        let base = Instant::now();
        // 刚刚被 bt_disconnect 关掉抢连资格
        let mut st = FollowState {
            armed: false,
            ..FollowState::default()
        };
        for secs in 0..60 {
            assert_eq!(
                step(&mut st, base, secs, true, false),
                FollowAction::None,
                "电脑一直在放音 + 用户刚断开 → 不能抢回来"
            );
        }
        // 音乐停了以后又响起，才允许抢（第一拍就动手）
        step(&mut st, base, 61, false, false);
        assert_eq!(step(&mut st, base, 63, true, false), FollowAction::Steal);
    }

    #[test]
    fn one_playback_session_only_tries_a_few_times() {
        let base = Instant::now();
        let mut st = FollowState::default();
        step(&mut st, base, 0, false, false);
        let mut steals = 0;
        // 一直连不上：每 3 秒一次，最多 12 次
        for secs in 0..200 {
            if step(&mut st, base, secs, true, false) == FollowAction::Steal {
                steals += 1;
            }
        }
        assert_eq!(steals, 12, "一轮放音最多试 12 次就罢手");
    }

    #[test]
    fn outside_the_cool_down_speed_wins_over_filtering() {
        // 冷静期之外, 一声响动就足够让我们去连 —— 用户要的是"立刻连回来"。
        // 假信号只在"刚让位"那几秒出现, 那种情况由 RELEASE_GRACE 挡住。
        let base = Instant::now();
        let mut st = FollowState::default();
        step(&mut st, base, 0, false, false);
        assert_eq!(step(&mut st, base, 1, true, false), FollowAction::Steal);
    }
}
