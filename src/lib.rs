pub mod aap;
pub mod aes;
pub mod audio;
pub mod auto_volume;
pub mod ble;
pub mod bluez;
pub mod caps;
pub mod client;
pub mod commands;
pub mod completions;
pub mod config;
pub mod eq;
pub mod exitcode;
pub mod history;
pub mod ipc;
pub mod json;
pub mod keys;
pub mod l2cap;
pub mod logging;
pub mod mic;
pub mod model;
pub mod stats;
pub mod surround;
pub mod xdg;
pub mod zh;

pub use caps::{Capabilities, Model};
pub use ipc::{EqInfo, OkPayload, PressSide, Request, Response, WatchRole, socket_path};
pub use model::{
    AudioState, Battery, BtState, ConvAwareness, DeviceInfo, DeviceState, EarStatus, Event, InEar,
    MicSelection, Mode, PairedDevice, PodSettings, PressAction, PressCounts, PressKind, Profile,
    Side, SpatialAudio,
};
