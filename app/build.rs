fn main() {
    slint_build::compile("ui/app.slint").expect("slint");

    // The exe's own icon (Explorer, shortcuts, the taskbar before the window opens) and name
    // (Task Manager shows the description, which would otherwise be the crate's name).
    println!("cargo:rerun-if-changed=icons/ember.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("icons/ember.ico")
            .set("FileDescription", "Ember")
            .set("ProductName", "Ember")
            .set("OriginalFilename", "ember.exe")
            .compile()
            .expect("icon resource");
    }

    // From the gitignored secrets.toml: our fanart.tv project key (`fanart_key = "…"`; without
    // it the app shows no artist logos) and Spotify Client ID (`spotify_client_id = "…"`;
    // without it, signing in to Spotify asks for one).
    println!("cargo:rerun-if-changed=../secrets.toml");
    let secrets = std::fs::read_to_string("../secrets.toml").unwrap_or_default();
    for name in ["fanart_key", "spotify_client_id"] {
        let value = secrets
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == name).then(|| v.trim().trim_matches('"').to_string())
            })
            .unwrap_or_default();
        println!("cargo:rustc-env={}={value}", name.to_uppercase());
    }
}
