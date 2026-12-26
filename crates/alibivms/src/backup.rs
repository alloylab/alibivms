//! One snapshot per local calendar day, including launch after a missed midnight.
use std::{cell::Cell, fs, path::Path, rc::Rc};

use anyhow::Context;
use gtk::glib;
use time::Date;

use crate::{
    app::App,
    config::{Config, write_private_with},
    files::move_exclusive,
};

pub struct Daily {
    valid: Cell<bool>,
    last: Cell<Option<Date>>,
    warned: Cell<bool>,
}

impl Daily {
    pub fn new(valid: bool) -> Self {
        Self {
            valid: Cell::new(valid),
            last: Cell::new(None),
            warned: Cell::new(false),
        }
    }

    pub fn start(&self, app: &Rc<App>) {
        self.check(app);
        let weak = Rc::downgrade(app);
        // A local date check also catches sleep, DST and time zone changes.
        glib::timeout_add_seconds_local(60, move || {
            let Some(app) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            app.backups.check(&app);
            glib::ControlFlow::Continue
        });
    }

    pub fn saved(&self, app: &App) {
        self.valid.set(true);
        self.check(app);
    }

    fn check(&self, app: &App) {
        if !self.valid.get() {
            return;
        }
        if let Err(e) = self.run() {
            tracing::warn!(error = %e, "daily settings backup failed");
            if !self.warned.replace(true) {
                app.toast(format!(
                    "Settings backup failed. Will retry automatically. {e:#}"
                ));
            }
        } else {
            self.warned.set(false);
        }
    }

    fn run(&self) -> anyhow::Result<()> {
        let now = glib::DateTime::now_local()?;
        let today = Date::from_calendar_date(
            now.year(),
            (now.month() as u8).try_into()?,
            now.day_of_month() as u8,
        )?;
        if self.last.get() != Some(today) && snapshot(&Config::path(), today)? {
            self.last.set(Some(today));
        }
        Ok(())
    }
}

fn backup_date(name: &str) -> Option<Date> {
    let date = name.strip_prefix("config-")?.strip_suffix(".bak")?;
    let mut parts = date.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse::<u8>().ok()?.try_into().ok()?;
    let day = parts.next()?.parse().ok()?;
    let parsed = Date::from_calendar_date(year, month, day).ok()?;
    (date == parsed.to_string()).then_some(parsed)
}

fn snapshot(source: &Path, today: Date) -> anyhow::Result<bool> {
    let dir = source
        .parent()
        .context("settings directory missing")?
        .join("backups");
    let target = dir.join(format!("config-{today}.bak"));
    if !target.try_exists()? {
        // Copy the saved bytes so encrypted settings never pass through a plaintext backup.
        let bytes = match fs::read(source) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(!bytes.is_empty(), "empty settings file");
        fs::create_dir_all(&dir)?;
        write_private_with(&target, &bytes, move_exclusive)?;
    }
    let meta = fs::symlink_metadata(&target)?;
    anyhow::ensure!(
        meta.is_file() && meta.len() > 0,
        "invalid backup at {}",
        target.display()
    );
    // Prune only after today's snapshot exists. Leave other files and future dates alone.
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if let Some(date) = backup_date(&entry.file_name().to_string_lossy())
            && (today - date).whole_days() >= 7
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    #[test]
    fn launch_midnight_and_retention() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let source = root.join("config.json");
        let dir = root.join("backups");
        fs::create_dir_all(&dir).unwrap();
        let start = date!(2024 - 02 - 26);
        assert!(!snapshot(&source, start).unwrap());
        fs::write(&source, b"protected\0\xff").unwrap();
        snapshot(&source, start).unwrap();
        fs::write(&source, b"changed").unwrap();
        snapshot(&source, start).unwrap();
        let first = dir.join("config-2024-02-26.bak");
        assert_eq!(fs::read(&first).unwrap(), b"protected\0\xff");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&first).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        for i in 1..=7 {
            snapshot(&source, start + time::Duration::days(i)).unwrap();
        }
        assert!(!first.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 7);
        assert!(dir.join("config-2024-02-29.bak").exists());
        fs::write(dir.join("manual.bak"), "manual").unwrap();
        fs::write(dir.join("config-2024-02-31.bak"), "invalid date").unwrap();
        snapshot(&source, date!(2025 - 01 - 01)).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        assert_eq!(
            fs::read(dir.join("config-2025-01-01.bak")).unwrap(),
            b"changed"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
