//! The Windows service: owns the ETW session and serves it over the pipe.
//!
//! Real-time ETW needs administrator rights, the tray must not, so the privileged half is this small
//! `LocalSystem` service. It never touches displays, windows or other processes: it only consumes
//! the DXGI, Direct3D 11, DWM and Kernel-Process event streams, exactly like `PresentMon`. The one
//! other thing it does is keep autogamma's entry in Settings > Apps > Installed apps up to date when it
//! starts ([`crate::install::list_in_installed_apps`]).

use std::ffi::OsString;
use std::sync::mpsc;
use std::time::Duration;

use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
use windows_service::{define_windows_service, service_dispatcher};

use crate::pipe::PipeServer;
use crate::pump::{Pump, SERVICE_SESSION};

pub const SERVICE_NAME: &str = "autogamma";
pub const DISPLAY_NAME: &str = "autogamma presentation monitor";
pub const DESCRIPTION: &str = "Watches which apps present HDR or SDR (via ETW, like PresentMon) so the \
                               autogamma tray app can switch SDR gamma correction automatically.";

/// Exit code reported to the SCM when startup fails, so its failure actions (restart) kick in.
const STARTUP_FAILED: u32 = 1;
/// Exit code reported when detection stops working while running, for the same reason. Carrying on
/// would leave the tray trusting a frozen picture of the desktop.
const DETECTOR_FAILED: u32 = 2;

/// Why the service stops.
enum Stop {
    Requested,
    DetectorFailed(String),
}

define_windows_service!(ffi_service_main, service_main);

/// Hands the process to the service control dispatcher. Returns when the service has stopped.
pub fn run() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(e) = run_service() {
        tracing::error!("service failed: {e:#}");
    }
}

fn run_service() -> anyhow::Result<()> {
    let (stop_tx, stop_rx) = mpsc::channel();
    let failed_tx = stop_tx.clone();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
            let _ = stop_tx.send(Stop::Requested);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    report(status, ServiceState::StartPending, 0, Duration::from_secs(15))?;

    let on_failure = move |reason| {
        let _ = failed_tx.send(Stop::DetectorFailed(reason));
    };
    let started = Pump::start(SERVICE_SESSION, on_failure)
        .map_err(anyhow::Error::from)
        .and_then(|pump| Ok((PipeServer::start(pump.hub().clone(), crate::VERSION)?, pump)));
    let (server, pump) = match started {
        Ok(running) => running,
        Err(e) => {
            tracing::error!("startup failed: {e:#}");
            report(status, ServiceState::Stopped, STARTUP_FAILED, Duration::ZERO)?;
            return Ok(());
        }
    };
    report(status, ServiceState::Running, 0, Duration::ZERO)?;
    tracing::info!(version = crate::VERSION, "service running");
    // Once running, so a version whose start fails and is rolled back never lists itself.
    if let Err(e) = crate::install::list_in_installed_apps() {
        tracing::warn!("{e:#}");
    }

    let exit = match stop_rx.recv() {
        Ok(Stop::DetectorFailed(reason)) => {
            tracing::error!("detection failed ({reason}); stopping so Windows restarts the service");
            DETECTOR_FAILED
        }
        Ok(Stop::Requested) | Err(_) => 0,
    };
    report(status, ServiceState::StopPending, 0, Duration::from_secs(10))?;
    drop(server);
    drop(pump);
    report(status, ServiceState::Stopped, exit, Duration::ZERO)?;
    tracing::info!("service stopped");
    Ok(())
}

fn report(
    status: ServiceStatusHandle,
    state: ServiceState,
    exit: u32,
    wait_hint: Duration,
) -> windows_service::Result<()> {
    let controls_accepted = if state == ServiceState::Running {
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
    } else {
        ServiceControlAccept::empty()
    };
    status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted,
        exit_code: if exit == 0 { ServiceExitCode::Win32(0) } else { ServiceExitCode::ServiceSpecific(exit) },
        checkpoint: 0,
        wait_hint,
        process_id: None,
    })
}
