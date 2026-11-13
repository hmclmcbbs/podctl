//! Simplified-Chinese labels for the tray and the bubble.
//!
//! Terminology follows Apple's Simplified-Chinese UI where it exists:
//! 降噪 / 通透模式 / 自适应 / 噪声控制 / 对话感知 / 入耳检测 / 均衡器 …

use crate::caps::Model;
use crate::{MicSelection, Mode, Profile};

pub const CONNECTED: &str = "已连接";
pub const NOT_CONNECTED: &str = "未连接";
pub const NOT_PAIRED: &str = "未配对";
pub const CONNECTING: &str = "正在连接…";
pub const DISCONNECTED: &str = "已断开连接";
pub const LAST_SEEN: &str = "上次出现";
pub const CONNECT: &str = "连接";
pub const DISCONNECT: &str = "断开连接";
pub const PAIR_HINT: &str = "未配对 — 运行“podctl pair”";
pub const NOISE_CONTROL: &str = "噪声控制";
pub const OFF: &str = "关闭";
pub const CONVERSATION_AWARENESS: &str = "对话感知";
pub const VOLUME: &str = "音量";
pub const VOLUME_MUTED: &str = "音量（静音）";
pub const MUTE: &str = "静音";
pub const AUDIO_OUTPUT: &str = "音频输出";
pub const MUSIC: &str = "音乐（高品质）";
pub const CALLS: &str = "通话（耳机）";
pub const DEFAULT_OUTPUT: &str = "默认输出";
pub const MORE: &str = "更多";
pub const EAR_DETECTION: &str = "自动入耳检测";
pub const MICROPHONE: &str = "麦克风";
pub const AUTOMATIC: &str = "自动";
pub const ALWAYS_LEFT: &str = "始终左耳";
pub const ALWAYS_RIGHT: &str = "始终右耳";
pub const LEFT_EAR: &str = "左耳";
pub const RIGHT_EAR: &str = "右耳";
pub const SETTINGS: &str = "设置";
pub const EQUALIZER: &str = "均衡器";
pub const MICROPHONE_SOURCE: &str = "麦克风来源";
pub const LISTEN_FOR_CASE: &str = "监听充电盒（BLE）";
pub const BALANCE: &str = "平衡";
pub const CROSSFEED: &str = "交叉馈电";
pub const MONO: &str = "单声道";
pub const SURROUND: &str = "7.1 虚拟环绕声";
pub const FREQUENCY_RESPONSE: &str = "频率响应…";
pub const SHOW_BUBBLE: &str = "显示气泡";
pub const QUIT: &str = "退出";
pub const START_DAEMON: &str = "启动 podctld";
pub const DAEMON_DOWN: &str = "podctld 未运行";
pub const STARTING_DAEMON: &str = "正在启动 podctld";
pub const CASE: &str = "充电盒";
pub const CHARGING: &str = "充电中";
pub const BATTERY: &str = "电池";
pub const LEFT: &str = "左";
pub const RIGHT: &str = "右";
pub const AIRPODS: &str = "AirPods";

/// Listening mode, as iOS names it.
#[must_use]
pub fn mode(m: Mode) -> &'static str {
    match m {
        Mode::Off => OFF,
        Mode::NoiseCancellation => "降噪",
        Mode::Transparency => "通透模式",
        Mode::Adaptive => "自适应",
    }
}

/// Bluetooth audio profile.
#[must_use]
pub fn profile(p: Profile) -> &'static str {
    match p {
        Profile::HighQuality => MUSIC,
        Profile::Headset => CALLS,
        Profile::Off => OFF,
    }
}

/// Which bud is the microphone.
#[must_use]
pub fn mic(m: MicSelection) -> &'static str {
    match m {
        MicSelection::Auto => AUTOMATIC,
        MicSelection::AlwaysLeft => ALWAYS_LEFT,
        MicSelection::AlwaysRight => ALWAYS_RIGHT,
    }
}

/// Apple's Simplified-Chinese product names.
#[must_use]
pub fn model(m: Model) -> &'static str {
    match m {
        Model::Gen1 => "AirPods（第 1 代）",
        Model::Gen2 => "AirPods（第 2 代）",
        Model::Gen3 => "AirPods（第 3 代）",
        Model::Gen4 => "AirPods 4",
        Model::Gen4Anc => "AirPods 4（主动降噪）",
        Model::Pro => "AirPods Pro",
        Model::Pro2 => "AirPods Pro（第 2 代）",
        Model::Pro2UsbC => "AirPods Pro（第 2 代，USB-C）",
        Model::Pro3 => "AirPods Pro（第 3 代）",
        Model::Max => "AirPods Max",
        Model::MaxUsbC => "AirPods Max（USB-C）",
        Model::Max2 => "AirPods Max 2",
        Model::Unknown => AIRPODS,
    }
}

/// Chinese name for a built-in EQ preset; unknown ids pass through.
#[must_use]
pub fn preset(id: &str) -> &str {
    match id {
        "airpods-pro-crinacle" => "AirPods Pro（Crinacle）",
        "bass-boost" => "低音增强",
        "bass-extreme" => "超重低音",
        "classical" => "古典",
        "electronic" => "电子",
        "flat" => "平直",
        "hip-hop" => "嘻哈",
        "jazz" => "爵士",
        "podcast" => "播客 / 语音",
        "rock" => "摇滚",
        "sub-bass" => "超低频",
        "treble-air" => "空气感与细节",
        "vocal-clarity" => "人声清晰",
        "vocal-forward" => "人声突出",
        // 下载的 AutoEq 曲线（FluidEQ 数据集）
        "ap2-rtings" => "AirPods（第 2 代）· Rtings",
        "ap3-rtings" => "AirPods（第 3 代）· Rtings",
        "apmax-rtings" => "AirPods Max · Rtings",
        "apmax-rtings-2" => "AirPods Max · Rtings（另一目标）",
        "apmax-crinacle" => "AirPods Max · crinacle",
        "apmax-oratory1990" => "AirPods Max · oratory1990",
        "apmax-oratory1990-pleather" => "AirPods Max · oratory1990（皮耳罩）",
        "appro2-rtings" => "AirPods Pro（第 2 代）· Rtings",
        "appro-crinacle" => "AirPods Pro · crinacle",
        "appro-hypethesonics" => "AirPods Pro · HypetheSonics",
        "appro-rtings" => "AirPods Pro · Rtings",
        "appro-superreview" => "AirPods Pro · Super Review",

        _ => id,
    }
}
