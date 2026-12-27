macro_rules! put_fields {
    ($object:expr; $($key:literal : $value:expr),+ $(,)?) => {{
        let fields = $object.as_object_mut().expect("object fields");
        $($crate::protocol::insert_field(fields, $key, serde_json::Value::from($value));)+
    }};
}

macro_rules! object {
    ($($key:literal : $value:expr),* $(,)?) => {{
        let mut fields = serde_json::Map::new();
        $($crate::protocol::insert_field(&mut fields, $key, serde_json::Value::from($value));)*
        serde_json::Value::Object(fields)
    }};
}

#[cfg(unix)]
pub mod a2a;
pub mod ade;
pub mod alloc_cap;
pub mod control;
pub mod debug_cli;
pub mod delegation;
pub mod delivery;
pub mod error;
pub mod events;
pub mod harness;
pub mod management;
pub mod mcp_server;
pub mod metrics;
pub mod observability;
mod observation;
pub mod preview;
pub mod protocol;
pub mod runs;
pub mod sandbox;
pub mod stream;
pub mod swarm;
mod task_info;
mod telemetry;
pub mod turn;
mod ui_assets;
mod ui_preferences;
pub mod ui_server;
pub mod usage;
