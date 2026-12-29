//! Embed the brand icon into Windows executables (Explorer/taskbar
//! ICON resource). The egui runtime window icon covers the title
//! bar; without this resource the .exe has no icon at all. No-op on
//! non-Windows build hosts (including Linux cross-checks).

fn main() {
    println!("cargo:rerun-if-changed=assets/streamcast.ico");
    #[cfg(windows)]
    embed_icon();
}

#[cfg(windows)]
fn embed_icon() {
    if let Err(e) = winresource::WindowsResource::new()
        .set_icon("assets/streamcast.ico")
        .compile()
    {
        panic!("failed to embed Windows icon: {e}");
    }
}
