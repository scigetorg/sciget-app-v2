mod state;
#[cfg(test)]
mod tests;
mod theme;
mod view;

use rune::{App, AppSpec, CloseResponse, QuitResponse, Tx};

use crate::state::{APP_ID, APP_NAME, AppState, Overlay, SCENES};

fn on_close_request(s: &mut AppState, _tx: &mut Tx) -> CloseResponse {
    if s.session.is_active() {
        s.overlay = Overlay::ConfirmQuit;
        CloseResponse::Defer
    } else {
        CloseResponse::Close
    }
}

fn on_quit_request(s: &mut AppState, _tx: &mut Tx) -> QuitResponse {
    if s.session.is_active() {
        s.overlay = Overlay::ConfirmQuit;
        QuitResponse::Defer
    } else {
        QuitResponse::Quit
    }
}

fn main() {
    rune::handoff::Handoff::new().init();
    rune::prewarm_gpu();

    let headless = rune::is_headless();
    rune::set_app_id(APP_ID);

    if !headless && !rune::single_instance(APP_ID) {
        return;
    }

    let spec = AppSpec::<AppState> {
        min_size: Some((720.0, 520.0)),
        scenes: SCENES,
        ..AppSpec::new(
            APP_NAME,
            (980.0, 680.0),
            AppState::default_for_scene,
            view::view,
        )
    };

    App::new(spec)
        .on_close_request(on_close_request)
        .on_quit_request(on_quit_request)
        .run();
}
