//! The engine label /info reports must follow what actually happened, not
//! what was selected. Needs no display and no browser: the boot is made to
//! fail on purpose (Chrome is pointed at a path that does not exist).

/// MUT:shared-label -- make the engine label a per-clone String again, or stop
/// a failed boot from writing it, and /info keeps reporting the backend it
/// selected and never "none".

#[tokio::test(flavor = "multi_thread")]
async fn failed_boot_is_reported_as_none() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: set before the server starts and never touched again; no other
    // test in this binary reads these while it runs (the harness runs the
    // tests in a file one at a time unless told otherwise, and this is the
    // only test here that starts a Chrome-backed server).
    unsafe {
        std::env::set_var("SHIRABE_BACKEND", "chrome");
        std::env::set_var("CHROME_PATH", "/nonexistent");
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(async move {
        let cfg = shirabe::DebugServerConfig {
            base_url: "about:blank".to_string(),
            dev_port: 0,
            dist_dir: "(test)".to_string(),
            package_name: "shirabe".to_string(),
            proxy: None,
        };
        let _ = shirabe::start_debug_server(cfg, port).await;
    });
    let client = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/info"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            && let Ok(info) = r.json::<serde_json::Value>().await
        {
            // Wait past the boot attempt: the label is "chrome" until the
            // spawn fails, then "none".
            if info["data"]["browser_engine"] == serde_json::json!("none") {
                assert_eq!(
                    info["data"]["browser_connected"],
                    serde_json::json!(false),
                    "{info}"
                );
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a failed boot never reached /info as none"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    unsafe {
        std::env::remove_var("SHIRABE_BACKEND");
        std::env::remove_var("CHROME_PATH");
    }
}
