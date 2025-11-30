use alloc::string::ToString;
use embassy_executor::{task, Spawner};
use embassy_net::{self, DhcpConfig, Runner, Stack, StackResources};
use embassy_time::{Duration, Timer};
use esp_hal::rng::Rng;
use esp_radio::wifi::{ClientConfig, ModeConfig, WifiController, WifiDevice, WifiStaState};
use defmt::{info, error};
use crate::make_static;

const SSID: &str = env!("SSID_NAME");
const PASSWORD: &str = env!("SSID_PASS");

pub async fn wait_for_connection(stack: &embassy_net::Stack<'static>) {
    loop {
        if stack.is_link_up() {
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }
    loop {
        if let Some(config) = stack.config_v4() {
            info!("Got IP: {}", config.address);
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }
}

pub fn init(
    spawner: &Spawner,
    wifi_peripheral: esp_hal::peripherals::WIFI<'static>,
) -> Stack<'static> {
    let radio_init = &*make_static!(
        esp_radio::Controller<'static>,
        esp_radio::init().expect("Failed to initialize Wi-Fi/BLE controller")
    );
    let (wifi_controller, interfaces) =
        esp_radio::wifi::new(&radio_init, wifi_peripheral, Default::default())
            .expect("Failed to initialize Wi-Fi controller");

    let wifi_interface = interfaces.sta;

    let rng = Rng::new();
    
    let dhcp_config = DhcpConfig::default();
    let config = embassy_net::Config::dhcpv4(dhcp_config);

    let (stack, runner) = embassy_net::new(
        wifi_interface,
        config,
        make_static!(StackResources<3>, StackResources::<3>::new()),
        rng.random() as u64 | ((rng.random() as u64) << 32),
    );

    spawner
        .spawn(connection_handler(wifi_controller))
        .expect("Failed to spawn connection handler");
    spawner
        .spawn(network_runner(runner))
        .expect("Failed to spawn network runner");

    stack
}

#[task]
pub async fn connection_handler(mut wifi_controller: WifiController<'static>) {
    loop {
        match esp_radio::wifi::sta_state() {
            WifiStaState::Connected => {
                wifi_controller
                    .wait_for_event(esp_radio::wifi::WifiEvent::StaDisconnected)
                    .await;
                Timer::after(Duration::from_secs(1)).await;
            }
            _ => {}
        }

        if !matches!(wifi_controller.is_started(), Ok(true)) {
            let client_config = ModeConfig::Client(
                ClientConfig::default()
                    .with_ssid(SSID.to_string())
                    .with_password(PASSWORD.to_string()),
            );

            wifi_controller
                .set_config(&client_config)
                .expect("Failed to set Wi-Fi config");
            wifi_controller
                .start_async()
                .await
                .expect("Failed to start Wi-Fi controller");

            let scan_config = esp_radio::wifi::ScanConfig::default().with_max(10);
            let result = wifi_controller.scan_with_config_async(scan_config).await;

            if result.is_err() {
                error!("Wi-Fi scan failed: {}", result.err());
                continue;
            }
        }
        match wifi_controller.connect_async().await {
            Ok(_) => {
                info!("Connected to Wi-Fi");
            }
            Err(e) => {
                error!("Failed to connect to Wi-Fi: {}", e);
                Timer::after(Duration::from_secs(5)).await;
            }
        }
    }
}

#[task]
pub async fn network_runner(mut runner: Runner<'static, WifiDevice<'static>>) -> ! {
    runner.run().await
}
