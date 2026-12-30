// TLS backend selection (mutually exclusive; `tls-native` is the default).
#[cfg(all(feature = "tls-native", feature = "tls-rustls"))]
compile_error!(
    "pir-phone-server: features `tls-native` and `tls-rustls` are mutually \
     exclusive. Enable exactly one."
);
#[cfg(not(any(feature = "tls-native", feature = "tls-rustls")))]
compile_error!(
    "pir-phone-server: no TLS backend selected. Enable exactly one of \
     `tls-native` (default) or `tls-rustls`."
);

pub mod auth;
pub mod config;
pub mod http;
pub mod metrics;
pub mod outbound;
pub mod protocol;
pub mod push;
pub mod registry;
pub mod state;
pub mod store;
pub mod ws;
