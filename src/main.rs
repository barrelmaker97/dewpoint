use btleplug::api::{Central, CentralEvent, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::{Adapter, Manager, PeripheralId};
use clap::Parser;
use dbus::message::MatchRule;
use env_logger::{Builder, Env};
use futures::{Stream, StreamExt};
use log::{debug, error, info, warn};
use metrics_exporter_prometheus::PrometheusBuilder;
use metrics_util::MetricKindMask;
use std::error::Error;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use tokio::time::sleep;

const SCAN_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Returns the first available Bluetooth adapter on the system.
async fn get_adapter(manager: &Manager) -> Result<Adapter, btleplug::Error> {
    let adapters = manager.adapters().await?;
    adapters.into_iter().next().ok_or(btleplug::Error::DeviceNotFound)
}

/// Returns the current Unix timestamp in seconds. Returns zero if the system clock is before the
/// Unix epoch.
fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Decodes a single manufacturer-data advertisement and, if it is a valid Govee H5075 reading from
/// an allowed sensor, records it to the Prometheus metrics.
async fn process_advertisement(adapter: &Adapter, id: &PeripheralId, data: &[u8], allowlist: &[String]) {
    let Some(reading) = dewpoint::decode_h5075(data) else { return };
    if !reading.is_valid() {
        debug!("Ignoring invalid reading: {reading:?}");
        return;
    }

    // The advertisement event carries only the payload, so look up the peripheral to resolve its
    // address, name, and signal strength. Properties may not be populated yet immediately after
    // discovery; in that case skip this advertisement and wait for the next broadcast.
    let Ok(peripheral) = adapter.peripheral(id).await else {
        debug!("Failed to look up advertising peripheral; skipping");
        return;
    };
    let Ok(Some(props)) = peripheral.properties().await else {
        debug!("No properties available yet for advertising device; skipping");
        return;
    };
    let address = props.address.to_string();

    if !dewpoint::is_allowed(&address, allowlist) {
        return;
    }
    let name = props.local_name.unwrap_or_default();
    dewpoint::record_reading(&address, &name, props.rssi, &reading, unix_now());
}

#[derive(Debug, PartialEq, Eq)]
enum ScanEnd {
    Shutdown,
    BluezOwnerLost,
    EventStreamClosed,
    OwnerWatchClosed,
}

async fn wait_for_bluez_loss(changes: &mut (impl Stream<Item = (String, String, String)> + Unpin)) -> ScanEnd {
    while let Some((name, old_owner, _)) = changes.next().await {
        if name == "org.bluez" && !old_owner.is_empty() {
            return ScanEnd::BluezOwnerLost;
        }
    }
    ScanEnd::OwnerWatchClosed
}

async fn scan_once(
    manager: &Manager,
    args: &dewpoint::Args,
    shutdown_rx: &mut oneshot::Receiver<()>,
    owner_watch: impl Future<Output = ScanEnd>,
) -> Result<ScanEnd, btleplug::Error> {
    let start_scan = async {
        let adapter = get_adapter(manager).await?;
        let events = adapter.events().await?;
        adapter.start_scan(ScanFilter::default()).await?;
        Ok::<_, btleplug::Error>((adapter, events))
    };
    let (adapter, mut events) = tokio::select! {
        biased;
        _ = &mut *shutdown_rx => return Ok(ScanEnd::Shutdown),
        result = start_scan => result?,
    };
    info!("Scanning for Govee H5075 advertisements...");

    let reason = tokio::select! {
        biased;
        _ = &mut *shutdown_rx => ScanEnd::Shutdown,
        reason = owner_watch => reason,
        () = async {
            while let Some(event) = events.next().await {
                if let CentralEvent::ManufacturerDataAdvertisement { id, manufacturer_data } = event
                    && let Some(data) = manufacturer_data.get(&dewpoint::GOVEE_COMPANY_ID)
                {
                    process_advertisement(&adapter, &id, data, &args.address).await;
                }
            }
        } => ScanEnd::EventStreamClosed,
    };

    if reason == ScanEnd::Shutdown {
        info!("Attempting graceful shutdown");
    }

    if let Err(err) = adapter.stop_scan().await {
        if reason == ScanEnd::Shutdown {
            error!("Failed to stop BLE scan during shutdown: {err}");
        } else {
            debug!("Failed to stop BLE scan: {err}");
        }
    }
    Ok(reason)
}

async fn run_scanner(
    manager: &Manager,
    args: &dewpoint::Args,
    mut shutdown_rx: oneshot::Receiver<()>,
) -> Result<(), Box<dyn Error>> {
    let (resource, connection) = dbus_tokio::connection::new_system_sync()?;
    let scan = async {
        let rule = MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
            .with_sender("org.freedesktop.DBus")
            .with_path("/org/freedesktop/DBus");
        let (_subscription, changes) = tokio::select! {
            _ = &mut shutdown_rx => return Ok(()),
            subscription = connection.add_match(rule) => subscription?.stream(),
        };
        let mut changes = changes.map(|(_, change)| change);

        loop {
            match scan_once(manager, args, &mut shutdown_rx, wait_for_bluez_loss(&mut changes)).await {
                Ok(ScanEnd::Shutdown) => return Ok(()),
                Ok(ScanEnd::BluezOwnerLost) => warn!("BlueZ disconnected; restarting BLE discovery"),
                Ok(ScanEnd::EventStreamClosed) => warn!("BLE event stream closed; restarting BLE discovery"),
                Ok(ScanEnd::OwnerWatchClosed) => return Err(io::Error::other("BlueZ owner watch closed").into()),
                Err(err) => warn!("Could not start BLE discovery; retrying: {err}"),
            }

            tokio::select! {
                _ = &mut shutdown_rx => return Ok(()),
                () = sleep(SCAN_RETRY_DELAY) => {}
            }
        }
    };

    tokio::select! {
        err = resource => Err(err.into()),
        result = scan => result,
    }
}

/// Waits for SIGINT or SIGTERM and then sends a shutdown signal.
async fn handle_signals(shutdown_tx: oneshot::Sender<()>) {
    let mut sigint = signal(SignalKind::interrupt()).expect("Failed to register SIGINT handler");
    let mut sigterm = signal(SignalKind::terminate()).expect("Failed to register SIGTERM handler");

    tokio::select! {
        _ = sigint.recv() => {
            debug!("Received SIGINT, sending shutdown signal");
        }
        _ = sigterm.recv() => {
            debug!("Received SIGTERM, sending shutdown signal");
        }
    };

    if shutdown_tx.send(()).is_err() {
        error!("Failed to send shutdown signal: the receiver may have dropped");
    }
}

#[tokio::main]
async fn main() {
    // Initialize logging
    Builder::from_env(Env::default().default_filter_or("info")).init();

    // Parse configuration
    let args = dewpoint::Args::parse();

    let manager = Manager::new().await.unwrap_or_else(|err| {
        error!("Could not connect to the system D-Bus: {err}");
        process::exit(1);
    });

    // Start prometheus exporter, expiring metrics for sensors that stop broadcasting
    let bind_addr = SocketAddr::new(args.bind_ip, args.bind_port);
    PrometheusBuilder::new()
        .with_http_listener(bind_addr)
        .idle_timeout(MetricKindMask::GAUGE, Some(Duration::from_secs(args.stale_after)))
        .install()
        .unwrap_or_else(|err| {
            error!("Failed to create prometheus exporter: {err}");
            process::exit(1);
        });
    dewpoint::describe_metrics();
    info!("Serving metrics on http://{bind_addr}/metrics");

    // Create a channel for shutdown signaling
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    // Start watching for signals
    tokio::spawn(handle_signals(shutdown_tx));

    // Start scanning
    if let Err(err) = run_scanner(&manager, &args, shutdown_rx).await {
        error!("BLE scanner failed: {err}");
        process::exit(1);
    }

    info!("Shutdown complete, goodbye");
}

#[cfg(test)]
mod tests {
    use super::{ScanEnd, wait_for_bluez_loss};
    use futures::{FutureExt, StreamExt, stream};

    fn change(name: &str, old: &str, new: &str) -> (String, String, String) {
        (name.to_owned(), old.to_owned(), new.to_owned())
    }

    #[test]
    fn ignores_unrelated_services_and_initial_bluez_owner() {
        let mut changes = stream::iter([change("org.example.Other", ":1.1", ""), change("org.bluez", "", ":1.2")])
            .chain(stream::pending());
        assert_eq!(wait_for_bluez_loss(&mut changes).now_or_never(), None);
    }

    #[tokio::test]
    async fn detects_bluez_loss_or_replacement() {
        for new_owner in ["", ":1.3"] {
            let mut changes = stream::iter([change("org.bluez", ":1.2", new_owner)]);
            assert_eq!(wait_for_bluez_loss(&mut changes).await, ScanEnd::BluezOwnerLost);
        }
    }
}
