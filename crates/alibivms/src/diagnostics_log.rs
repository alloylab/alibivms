//! Record source locations and static messages only. Dynamic fields can include RTSP URLs.
use std::{io::Write, path::Path, sync::mpsc};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;

pub struct Log(mpsc::SyncSender<String>);

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= 1024 * 1024) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    writeln!(options.open(path)?, "{} {text}", crate::sites::now())
}

impl Log {
    pub fn install() -> Self {
        let dir = crate::config::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("application.log");
        let (tx, rx) = mpsc::sync_channel::<String>(256);
        std::thread::spawn(move || {
            let _ = append(&path, concat!("start ", env!("CARGO_PKG_VERSION")));
            for line in rx {
                let _ = append(&path, &line);
            }
        });
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info.location().map(|l| l.to_string()).unwrap_or_default();
            let _ = append(
                &dir.join("crash.log"),
                &format!("panic {} {at}", env!("CARGO_PKG_VERSION")),
            );
            previous(info);
        }));
        Self(tx)
    }
}

/// Records only the static `message` field. Other fields can contain RTSP URLs.
#[derive(Default)]
struct StaticMessage(String);

impl tracing::field::Visit for StaticMessage {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_string();
        }
    }
}

impl<S: Subscriber> Layer<S> for Log {
    fn on_event(&self, event: &Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let m = event.metadata();
        if m.target().starts_with("alibivms") || m.target().starts_with("lapi") {
            let mut message = StaticMessage::default();
            event.record(&mut message);
            let _ = self.0.try_send(format!(
                "{} {} {} {}",
                m.level(),
                m.target(),
                m.name(),
                message.0
            ));
        }
    }
}

#[test]
fn rotates_without_copying_dynamic_fields() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("application.log");
    std::fs::write(&path, vec![0; 1024 * 1024]).unwrap();
    append(&path, "start").unwrap();
    assert!(path.with_extension("log.1").exists());
    assert!(std::fs::read_to_string(path).unwrap().ends_with("start\n"));
    std::fs::remove_dir_all(dir).unwrap();
}
