// Release builds on Windows are GUI apps: no console window behind the main one.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod audit;
mod backup;
mod bundle;
mod cloud_media;
mod config;
mod diagnostics_log;
mod download;
mod files;
mod motion;
mod rtsp_proxy;
mod rtsp_pull;
mod sites;
mod thumbnails;
mod ui;
mod update;
mod vault;
mod video;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use adw::prelude::*;
use tracing_subscriber::{EnvFilter, prelude::*};

fn main() -> gtk::glib::ExitCode {
    bundle::setup();
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(tracing_subscriber::fmt::layer().event_format(RedactingFormat))
        .with(diagnostics_log::Log::install())
        .init();
    quiet_harmless_gtk_warnings();
    if let Err(e) = gst::init() {
        eprintln!("GStreamer failed to start: {e}");
        return gtk::glib::ExitCode::FAILURE;
    }
    if let Err(e) = gstgtk4::plugin_register_static() {
        eprintln!("could not register the GTK video sink: {e}");
        return gtk::glib::ExitCode::FAILURE;
    }
    video::tune_decoders();
    app::rt();

    let application = adw::Application::builder()
        .application_id(ui::window::APP_ID)
        .build();
    let holder: Rc<RefCell<Option<Rc<app::App>>>> = Default::default();
    let failed = Rc::new(Cell::new(false));
    let f = failed.clone();
    application.connect_activate(move |application| {
        if let Some(a) = holder.borrow().as_ref() {
            a.window.present();
            return;
        }
        match ui::window::build(application) {
            Ok(a) => *holder.borrow_mut() = Some(a),
            Err(e) => {
                eprintln!("startup failed: {e:#}");
                f.set(true);
                let window = adw::ApplicationWindow::builder()
                    .application(application)
                    .title("Alibi VMS")
                    .default_width(480)
                    .default_height(300)
                    .build();
                let page = adw::StatusPage::builder()
                    .title("Could not start Alibi VMS")
                    .icon_name("dialog-error-symbolic")
                    .description(gtk::glib::markup_escape_text(&format!("{e:#}")))
                    .build();
                let toolbar = adw::ToolbarView::new();
                toolbar.add_top_bar(&adw::HeaderBar::new());
                toolbar.set_content(Some(&page));
                window.set_content(Some(&toolbar));
                window.present();
            }
        }
    });
    let code = application.run();
    if failed.get() {
        gtk::glib::ExitCode::FAILURE
    } else {
        code
    }
}

/// Default stderr formatting, with RTSP URLs (which can carry the local proxy token) redacted.
struct RedactingFormat;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for RedactingFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let mut buf = String::new();
        tracing_subscriber::fmt::format::Format::default().format_event(
            ctx,
            tracing_subscriber::fmt::format::Writer::new(&mut buf),
            event,
        )?;
        writer.write_str(&download::redact_url(&buf))
    }
}

/// GTK's Vulkan renderer warns on every resize that the swapchain is "suboptimal"
/// (`VK_SUBOPTIMAL_KHR`); it still presents correctly, so that one message is dropped.
fn quiet_harmless_gtk_warnings() {
    use gtk::glib;
    glib::log_set_writer_func(|level, fields| {
        let harmless = fields.iter().any(|f| {
            f.key() == "MESSAGE"
                && f.value_str()
                    .is_some_and(|m| m.contains("VK_SUBOPTIMAL_KHR"))
        });
        if harmless {
            return glib::LogWriterOutput::Handled;
        }
        glib::log_writer_default(level, fields)
    });
}
