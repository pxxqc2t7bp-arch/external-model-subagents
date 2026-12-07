#![cfg(unix)]
#[path = "common/codex_peer.rs"]
pub mod codex_peer;
use codex_peer::{exercise, Scenario::*};

#[test]
fn codex_protocol_scenarios() {
    for scenario in [
        Live,
        HandshakeFails,
        InvalidInitialize,
        LateSteerAck,
        StartUnsupported,
        SteerUnsupported,
        DisconnectedAfterStart,
        ThreadDisconnect,
        ResumeRejected,
        DisconnectedAfterSteer,
        SteerRejected,
        BetweenTurns,
    ] {
        eprintln!("{scenario:?}");
        exercise(scenario);
    }
}
