//! Typed method table. Each method is a unit struct implementing [`Method`],
//! so a client can write `client.call::<DaemonStatus>(&())`.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::daemon;
use crate::events;
use crate::handshake;

pub trait Method {
    const NAME: &'static str;
    type Params: Serialize + DeserializeOwned;
    type Result: Serialize + DeserializeOwned;
}

macro_rules! method {
    ($(#[$doc:meta])* $ty:ident, $name:literal, $params:ty, $result:ty) => {
        $(#[$doc])*
        pub struct $ty;
        impl Method for $ty {
            const NAME: &'static str = $name;
            type Params = $params;
            type Result = $result;
        }
    };
}

method!(
    /// Must be the first request on a connection.
    Hello,
    "daemon.hello",
    handshake::HelloParams,
    handshake::HelloResult
);
method!(DaemonStatus, "daemon.status", (), daemon::DaemonStatus);
method!(DaemonVersion, "daemon.version", (), daemon::DaemonVersion);
method!(
    /// Start receiving `event` notifications on this connection.
    Subscribe,
    "events.subscribe",
    events::SubscribeParams,
    events::SubscribeResult
);
method!(
    Unsubscribe,
    "events.unsubscribe",
    events::UnsubscribeParams,
    ()
);

/// Every method name the daemon serves, for clients and docs.
pub const ALL: &[&str] = &[
    Hello::NAME,
    DaemonStatus::NAME,
    DaemonVersion::NAME,
    Subscribe::NAME,
    Unsubscribe::NAME,
];
