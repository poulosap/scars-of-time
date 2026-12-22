//! Puts the Project Scars of Time icon into nds-recomp.exe (the builder). See assets/icon_build.rs.
include!("assets/icon_build.rs");

fn main() {
    embed_icon(std::path::Path::new("assets/icon.ico"));
}
