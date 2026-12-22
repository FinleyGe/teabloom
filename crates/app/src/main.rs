#[cfg(not(target_family = "wasm"))]
fn main() {
    teabloom_app::run_desktop();
}

#[cfg(target_family = "wasm")]
fn main() {}
