//! Project tasks for NeoDisk: `cargo xtask install`, `install --from stable`,
//! `uninstall`, `icons`, `package` and `manifest`. See `neo_xtask`.

use std::process::ExitCode;

use neo_theme::{Color, icons};
use neo_xtask::{AppInfo, Project};

const APPS: &[AppInfo] = &[
    AppInfo { bin: "neo-disk", id: "org.neo.Disk", name: "NeoDisk", former: "NeoDisk", glyph: icons::HARD_DRIVE, top: Color::hex(0x7BC96F), bottom: Color::hex(0x2E7D4F), ink: Color::WHITE, background: false },
];

fn main() -> ExitCode {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives in the workspace").to_path_buf();
    neo_xtask::main(Project { root, apps: APPS, repository: env!("CARGO_PKG_REPOSITORY") })
}
