//! The Linux socket shared by the daemon and Armada's root sudo authority.
#![cfg(target_os = "linux")]

pub use olo_armada_host_identity::{
    DEFAULT_HOST_USER as ACCOUNT, ELEVATION_GROUP as GROUP, ELEVATION_QUERY_TIMEOUT_MS as QUERY_TIMEOUT_MS, ELEVATION_SOCKET_PATH as SOCKET_PATH,
};
pub mod install;
pub mod wire;
