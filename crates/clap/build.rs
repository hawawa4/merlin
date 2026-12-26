//! Links the plugin so it can never be unloaded, and gives it the app's version.

fn main() {
    // The loader thread, sfizz's threads and the window's may still run when a host closes the
    // last instance; a host that then unloads the file would pull their code from under them.
    println!("cargo::rustc-cdylib-link-arg=-Wl,-z,nodelete");

    let manifest = "../../app/Cargo.toml";
    println!("cargo::rerun-if-changed={manifest}");
    println!("cargo::rerun-if-changed=build.rs");
    let text = std::fs::read_to_string(manifest).expect("app/Cargo.toml");
    let version = text
        .lines()
        .find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("a version in app/Cargo.toml");
    println!("cargo::rustc-env=MERLIN_VERSION={version}");
}
