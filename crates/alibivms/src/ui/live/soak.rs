//! Driven exclusively by scripts/full-app-soak.py with a disposable profile and loopback recorder.
use super::*;
use std::time::{Duration, Instant};

#[test]
#[ignore = "use scripts/full-app-soak.py to provide an isolated profile, display and recorder"]
fn full_application_soak() {
    let root = std::path::PathBuf::from(
        std::env::var_os("ALIBI_TEST_PROFILE").expect("use the soak runner"),
    );
    assert_eq!(crate::config::config_dir(), root.join("config/alibivms"));
    assert_eq!(crate::config::data_dir(), root.join("data/alibivms"));
    let limit = Duration::from_secs(
        std::env::var("ALIBI_TEST_SECONDS")
            .unwrap()
            .parse()
            .unwrap(),
    );
    gst::init().unwrap();
    gstgtk4::plugin_register_static().unwrap();
    crate::video::tune_decoders();
    crate::app::rt();
    let application = adw::Application::builder()
        .application_id("io.github.alloylab.alibivms.Soak")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let success = Rc::new(Cell::new(false));
    let passed = success.clone();
    application.connect_activate(move |application| {
        let app = match crate::ui::window::build(application) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("startup failed: {e:#}");
                application.quit();
                return;
            }
        };
        let live = app.live.borrow().as_ref().unwrap().clone();
        let start = Instant::now();
        let mut last = start;
        let mut previous = vec![0; 4];
        let mut samples = 0;
        let mut total = 0u64;
        let passed = passed.clone();
        glib::timeout_add_local(Duration::from_secs(5), move || {
            let elapsed = start.elapsed();
            let counts: Vec<_> = live.tiles.borrow().iter().map(|t| t.decoded_frames()).collect();
            let moving = counts.len() == 4 && counts.iter().zip(&previous).all(|(n, old)| n > old);
            let delay = last.elapsed();
            last = Instant::now();
            if !moving || delay > Duration::from_secs(15) {
                eprintln!("FAIL elapsed={elapsed:?} UI interval={delay:?} previous={previous:?} frames={counts:?}");
                app.window.close();
                return glib::ControlFlow::Break;
            }
            total += counts.iter().zip(&previous).map(|(n, old)| n - old).sum::<u64>();
            previous = counts;
            samples += 1;
            if samples == 1 || samples % 6 == 0 || elapsed >= limit {
                let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
                let metric = |prefix: &str| status.lines().find(|s| s.starts_with(prefix))
                    .and_then(|s| s.split_whitespace().nth(1)).unwrap_or("?");
                let files = std::fs::read_dir("/proc/self/fd").map_or(0, |entries| entries.count());
                eprintln!("elapsed={} frames={total} rss_kib={} threads={} fds={files} ui_ms={}",
                    elapsed.as_secs(), metric("VmRSS:"), metric("Threads:"), delay.as_millis());
            }
            if elapsed >= limit {
                passed.set(true);
                app.window.close();
                return glib::ControlFlow::Break;
            }
            // Periodically tear down the players and exercise both secondary views.
            if samples % 60 == 0 {
                previous.fill(0);
                app.stack.set_visible_child_name("playback");
                let stack = app.stack.clone();
                glib::timeout_add_local_once(Duration::from_millis(400), move || stack.set_visible_child_name("downloads"));
                let stack = app.stack.clone();
                glib::timeout_add_local_once(Duration::from_millis(800), move || stack.set_visible_child_name("live"));
            }
            glib::ControlFlow::Continue
        });
    });
    let exit = application.run_with_args(&["alibivms-soak"]);
    assert_eq!(exit, glib::ExitCode::SUCCESS);
    assert!(success.get(), "full application soak did not finish");
}
