pub mod hud;
mod platform;
mod updater;

#[cfg(test)]
mod tests;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    hud::settings::init();
    hud::persistence::init();
    updater::start();
    platform::run();
}
