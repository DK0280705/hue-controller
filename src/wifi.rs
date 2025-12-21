use alloc::string::ToString;
use embassy_executor::{task, Spawner};
use embassy_net::{self, DhcpConfig, Runner, Stack, StackResources};
use embassy_time::Timer;
use esp_hal::rng::Rng;
use esp_radio::wifi::{ModeConfig, WifiController, WifiDevice, WifiError, WifiStationState, sta::StationConfig};
use defmt::{info, error};
use crate::make_static;

const SSID: &str = env!("SSID_NAME");
const PASSWORD: &str = env!("SSID_PASS");

pub fn is_connected() -> bool {
    esp_radio::wifi::station_state() == WifiStationState::Connected
}

pub async fn wait_for_connection(stack: &embassy_net::Stack<'static>) {
    stack.wait_link_up().await; 
    stack.wait_config_up().await;
}

pub fn init(
    spawner: &Spawner,
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
) -> Result<Stack<'static>, WifiError> {
    let (mut wifi_controller, interfaces) = esp_radio::wifi::new(
        wifi_peripheral,
        Default::default()
    )?;
    wifi_controller.set_power_saving(esp_radio::wifi::PowerSaveMode::Minimum)?;

    let rng = Rng::new();
    
    let (stack, runner) = embassy_net::new(
        interfaces.station,
        embassy_net::Config::dhcpv4(DhcpConfig::default()),
        make_static!(StackResources<3>, StackResources::<3>::new()),
        rng.random() as u64 | ((rng.random() as u64) << 32),
    );

    spawner
        .spawn(connection_handler(wifi_controller))
        .expect("ConnectionHandler");
    spawner
        .spawn(network_runner(runner))
        .expect("Runner");

    Ok(stack)
}

#[task]
async fn connection_handler(mut wifi_controller: WifiController<'static>) {
    loop {
        match esp_radio::wifi::station_state() {
            WifiStationState::Connected => {
                wifi_controller
                    .wait_for_event(esp_radio::wifi::WifiEvent::StationDisconnected)
                    .await;
                Timer::after_secs(5).await;
            }
            _ => {}
        }

        if !matches!(wifi_controller.is_started(), Ok(true)) {
            info!("Starting Wifi Controller");
            let station_config = ModeConfig::Station(
                StationConfig::default()
                    .with_ssid(SSID.to_string())
                    .with_password(PASSWORD.to_string()),
            );

            wifi_controller
                .set_config(&station_config)
                .expect("WifiConfig");
            wifi_controller
                .start_async()
                .await
                .expect("WifiStart"); 
        }

        let scan_config = esp_radio::wifi::scan::ScanConfig::default().with_max(10);
        let result = wifi_controller.scan_with_config_async(scan_config).await;

        if let Ok(networks) = result {
            for network in networks.iter() {
                info!("Found network: SSID: {}", network.ssid); 
            }
        } else {
            error!("Wi-Fi scan returned no networks");
            continue;
        };
        
        match wifi_controller.connect_async().await {
            Ok(_) => {
                info!("Connected to Wi-Fi");
            }
            Err(e) => {
                error!("Failed to connect to Wi-Fi: {}", e);
                Timer::after_secs(5).await;
            }
        }
    }
}

#[task]
async fn network_runner(mut runner: Runner<'static, WifiDevice<'static>>) {
    runner.run().await
}
