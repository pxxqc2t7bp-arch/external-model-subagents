macro_rules! object {
    ($($key:literal : $value:expr),* $(,)?) => {{
        let mut fields = serde_json::Map::new();
        $($crate::protocol::insert_field(&mut fields, $key, serde_json::Value::from($value));)*
        serde_json::Value::Object(fields)
    }};
}

pub mod alloc_cap;
pub mod control;
pub mod debug_cli;
pub mod error;
pub mod events;
pub mod harness;
pub mod mcp_server;
pub mod metrics;
pub mod observability;
pub mod protocol;
pub mod runs;
pub mod sandbox;
pub mod stream;
pub mod swarm;
pub mod turn;
mod ui_assets;
pub mod ui_server;
pub mod usage;
