//! Starts Argus on Linux: options, paths, settings, the log and the sampler,
//! then the interface.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use argus_core::{MetaStore, SignatureStore, Snapshot, services::ServiceCatalog};

use crate::native_runtime::{self, Channel, Host, HostEvent};
use crate::sampler::{Control, Sampler};
use crate::service::RuleRunner;
use crate::settings::{self, SettingsStore, Theme};
use crate::{
    AppState, HistoryDir, Latest, Options, automation, catalog, disk_reads, frontend, helper_linux,
    hotkey, instance, language_plugins, logging, platform, program_linux, restart, shell,
    shutdown_all, updater,
};

pub fn run() -> anyhow::Result<()> {
    program_linux::init();
    let options = Options::parse();
    options.check()?;
    restart::record_identity(&options);
    // An AI client's bridge: before the single instance, which it is not.
    if let Some(code) = automation::run_mode(&options.identifier) {
        std::process::exit(code);
    }
    let paths = native_runtime::Paths::new(options.identifier.clone());
    let launch_args = std::env::args().collect::<Vec<_>>();
    restart::wait_for_previous(&launch_args);
    let _owner = match instance::acquire(&options.identifier, &launch_args) {
        Ok(Some(owner)) => owner,
        Ok(None) => return Ok(()),
        Err(error) => {
            error.report();
            return Err(anyhow::anyhow!(
                "single-instance startup failed: code={}",
                error.code().0
            ));
        }
    };
    catalog::register();
    platform::register_view_providers();
    let settings = SettingsStore::load_waiting(
        paths.app_config_dir()?.join("settings.json"),
        SettingsStore::read_patience(options.hidden),
    );
    let saved = settings.get();
    catalog::set_locale(saved.language.resolve());
    settings::apply_graphics_settings(&saved);
    logging::init(
        paths.app_log_dir()?.join("diagnostics"),
        launch_args.iter().any(|arg| arg == "--startup-trace"),
    )?;
    // Read before the log opened, the failure was not logged then.
    if let Some(failure) = settings.start_failure() {
        argus_core::diagnostics::warn("read settings", failure);
        log::warn!("settings: not read at start; this run uses the defaults and saves nothing");
    }
    log::info!(
        "Argus {} started; renderer=GPUI; platform={}; hidden={}; isolated_test={}",
        env!("ARGUS_VERSION"),
        std::env::consts::OS,
        options.hidden,
        options.test
    );
    if let Err(session) = platform::require_interactive_desktop() {
        log::error!("cannot start desktop interface: {session}");
        log::logger().flush();
        return Err(anyhow::anyhow!("{session}"));
    }
    helper_linux::startup();
    let local_data = paths.app_local_data_dir()?;
    let language_plugin = language_plugins::begin(&local_data, saved.language_plugin.as_deref());
    // Names, icons and versions of programs come from their desktop entries
    // (`collector::linux_icons`), not from this store.
    let meta = argus_core::diagnostics::startup_phase("host.metadata", MetaStore::inactive);
    let sampler = if options.fixture.is_some() {
        Sampler::inactive()
    } else {
        Sampler::spawn({
            let meta = meta.clone();
            move || argus_core::collector::Collector::new(meta)
        })
    };
    let app_state = AppState {
        sampler,
        elevated: is_root(),
        task_manager_start: false,
        meta,
        signatures: SignatureStore::inactive(),
        signature_checks: false,
        services: ServiceCatalog::default(),
        // The sampler applies the rules.
        rules: Arc::new(RuleRunner::inactive()),
    };
    let default = local_data.join("history");
    let configured = saved.history_dir.as_deref().unwrap_or(&default);
    // Settings that could not be read say where history goes and whether it
    // is recorded: nothing is this run, and no folder is made for the
    // defaults standing in.
    let unread = settings.unread();
    let history = if unread {
        configured.to_owned()
    } else {
        match argus_core::history::prepare_directory(&default, saved.history_dir.as_deref()) {
            Ok(actual) => {
                if actual != configured
                    && let Err(e) = settings.update(|s| s.history_dir = Some(actual.clone()))
                {
                    argus_core::diagnostics::file_failure("history save directory", &actual, &e);
                }
                actual
            }
            Err(e) => {
                argus_core::diagnostics::file_failure("history prepare directory", configured, &e);
                configured.to_owned()
            }
        }
    };
    let record_history = !unread
        && (!options.test || std::env::var_os("ARGUS_TEST_HISTORY").is_some_and(|v| v == "1"));
    // Before the interface restores a disk's details page and reads for it.
    disk_reads::install(&local_data);
    let history_dir = HistoryDir {
        path: RwLock::new(history.clone()),
        default: default.clone(),
        recording_allowed: record_history,
    };
    let (updates, _) = updater::init_updates(&options.identifier, unread);
    let host = Host::new(
        options.identifier.clone(),
        app_state,
        settings,
        hotkey::HotkeyState::default(),
        Latest::default(),
        history_dir,
        updates,
    );
    let sampler = &host.app().sampler;
    if record_history {
        sampler.send(Control::SetHistoryOptions(
            history.clone(),
            saved.history_options(),
        ));
        sampler.send(Control::SetHistoryDir(saved.history.then_some(history)));
    }
    if !options.test {
        sampler.send(Control::SetRules(saved.rules.clone()));
    }
    sampler.send(saved.background_intervals());
    sampler.send(Control::Subscribe(deliver(&host, options.test)));
    if saved.ai_access {
        automation::apply(&host, true);
    }
    platform::desktop::on_dark_changed({
        let host = host.clone();
        move |dark| {
            if host.settings().get().theme == Theme::System {
                host.emit(HostEvent::ThemeChanged { dark });
            }
        }
    });
    let output = argus_core::diagnostics::startup_phase("graphics.event-loop", || {
        frontend::run(host.clone(), options, language_plugin)
    });
    shutdown_all(&host);
    if output.is_ok() {
        log::logger().flush();
        leave(host.exit_code().unwrap_or(0));
    }
    output
}

fn is_root() -> bool {
    // SAFETY: reads this process's own identity.
    unsafe { libc::geteuid() == 0 }
}

/// Hands every sample to the tray and the interface.
fn deliver(host: &Host, test: bool) -> Channel<Snapshot> {
    let host = host.clone();
    // Failures the window has heard of: the sampler records history before it
    // sends the sample on, so a new one shows here.
    let failures_heard = AtomicU64::new(argus_core::history::write_failures_begun());
    let failure_changes_heard = AtomicU64::new(argus_core::history::write_failures_changed());
    Channel::new(move |snapshot: Snapshot| {
        if !test || shell::test_tray_delay().is_some() {
            shell::set_tray_reading(&snapshot);
        }
        *host.latest().0.write().unwrap() = Some(Arc::new(snapshot));
        let begun = argus_core::history::write_failures_begun();
        let changed = argus_core::history::write_failures_changed();
        let began = failures_heard.swap(begun, Ordering::AcqRel) != begun;
        let moved = failure_changes_heard.swap(changed, Ordering::AcqRel) != changed;
        match argus_core::history::latest_write_failure() {
            Some(failure) if began => host.emit(HostEvent::HistoryNotSaved(failure)),
            _ if began || moved => host.emit(HostEvent::HistorySavingChanged),
            _ => {}
        }
        host.wake();
        Ok(())
    })
}

/// `exit` runs the libraries' own cleanup while other threads go on. The
/// graphics driver's crashes the process when one of them is still drawing,
/// so it is left out: everything of Argus's own is written by now.
pub(crate) fn leave(code: i32) -> ! {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    // SAFETY: ends the process and touches no memory of its own.
    unsafe { libc::_exit(code) }
}
