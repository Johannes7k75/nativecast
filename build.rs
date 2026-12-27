//! Gives the program its icon and name on Windows.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        // Shown in the taskbar and the task manager.
        .set("FileDescription", "nativecast")
        .compile()
        .expect("icon");
}
