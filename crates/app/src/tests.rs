use rune::{CloseResponse, Env, QuitResponse, Runtime, Tx};
use sciget_core::{BackendKind, Session, TelemetryConsent};

use crate::state::{AppState, Overlay, SCENES};
use crate::view::view;
use crate::{on_close_request, on_quit_request};

#[test]
fn state_ledger_every_scene_renders_in_light_and_dark() {
    for &(name, setup) in SCENES {
        for dark in [false, true] {
            let mut s = AppState::default_for_scene();
            setup(&mut s);
            let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(dark, 1.0));
            rt.frame(0.0);
            assert!(
                rt.find("top-bar").is_some(),
                "scene '{name}' (dark={dark}) did not render top-bar"
            );
        }
    }
}

#[test]
fn t2_catalog_launch_favorite_and_quit_guard() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);

    // Toggle favorite on neuroimaging domain.
    let (x, y) = rt.find("fav-neuroimaging").expect("fav button");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    assert!(rt.state.is_favorite("neuroimaging"));

    // Launch neuroimaging on Built-in VM -> transitions to Preflight.
    let (x, y) = rt.find("launch-neuroimaging").expect("launch button");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.2);
    assert!(matches!(rt.state.session, Session::Preflight { .. }));
    assert!(rt.find("session-progress-card").is_some());

    // Closing or quitting while active defers and opens ConfirmQuit.
    let mut close_resp = CloseResponse::Close;
    rt.update(|s: &mut AppState, tx: &mut Tx| close_resp = on_close_request(s, tx));
    rt.frame(0.3);
    assert_eq!(close_resp, CloseResponse::Defer);
    assert_eq!(rt.state.overlay, Overlay::ConfirmQuit);

    let mut quit_resp = QuitResponse::Quit;
    rt.update(|s: &mut AppState, tx: &mut Tx| quit_resp = on_quit_request(s, tx));
    assert_eq!(quit_resp, QuitResponse::Defer);
}

#[test]
fn t2_engine_picker_and_telemetry_consent_flows() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    rt.frame(0.0);

    let (x, y) = rt.find("btn-engine-picker").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.1);
    assert_eq!(rt.state.overlay, Overlay::EnginePicker);

    let (x, y) = rt.find("select-engine-Docker").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.2);
    assert_eq!(rt.state.settings.default_backend, BackendKind::Docker);
    assert_eq!(rt.state.overlay, Overlay::None);

    // Open Consent overlay and accept telemetry.
    rt.update(|s: &mut AppState, _| s.overlay = Overlay::Consent);
    rt.frame(0.3);
    let (x, y) = rt.find("btn-consent-accept").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.4);
    assert_eq!(rt.state.settings.telemetry_consent, TelemetryConsent::On);
    assert_eq!(rt.state.overlay, Overlay::None);
}
