#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use defmt::{info};
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    clock::CpuClock, gpio::{Input, InputConfig, Level, Output, OutputConfig}, i2c::master::{Config, I2c}, time::Rate, timer::timg::TimerGroup
};
use hue_controller::{
    bridge,
    make_static,
    tsl::TslModule as TslModule,
    wifi,
};
use core::ptr::addr_of_mut;
// Use panic handler from esp-backtrace
use esp_backtrace as _;
use esp_println as _;

extern crate alloc;
// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

static mut PANIC_LED: Option<Output<'static>> = None;

#[allow(dead_code)]
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn custom_pre_backtrace() {
    // Turn on panic LED
    if let Some(led) = unsafe { (*addr_of_mut!(PANIC_LED)).as_mut() } {
        led.set_high();
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let peripherals = esp_hal::init(
        esp_hal::Config::default()
            .with_cpu_clock(CpuClock::_80MHz)
    );
    esp_alloc::heap_allocator!(size: 128 * 1024);

    unsafe {
        PANIC_LED = Some(
            Output::new(
                peripherals.GPIO4,
                Level::Low,
                OutputConfig::default(),
            )
        );
    }

    // Initialize and start the RTOS
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    let stack = wifi::init(&spawner, peripherals.WIFI);
    wifi::wait_for_connection(&stack).await; 

    let tls = make_static!(
        esp_mbedtls::Tls<'static>,
        esp_mbedtls::Tls::new(peripherals.SHA)
            .unwrap()
            .with_hardware_rsa(peripherals.RSA)
    );
    let dns_socket = make_static!(
        embassy_net::dns::DnsSocket<'static>,
        embassy_net::dns::DnsSocket::new(stack)
    );
    let tcp_state = make_static!(
        embassy_net::tcp::client::TcpClientState::<1, 4096, 4096>,
        embassy_net::tcp::client::TcpClientState::<1, 4096, 4096>::new()
    );
    let tcp_client = make_static!(
        embassy_net::tcp::client::TcpClient<'static, 1, 4096, 4096>,
        embassy_net::tcp::client::TcpClient::new(stack, tcp_state)
    );
    let tls_config = reqwless::client::TlsConfig::new(
        reqwless::TlsVersion::Tls1_2,
        reqwless::Certificates {
            ..Default::default()
        },
        tls.reference(), 
    );

    let http_client = make_static!(
        reqwless::client::HttpClient<'static, embassy_net::tcp::client::TcpClient<'static, 1, 4096, 4096>, embassy_net::dns::DnsSocket<'static>>,
        reqwless::client::HttpClient::new_with_tls(tcp_client, dns_socket, tls_config)
    ); 

    bridge::init(&spawner, http_client, stack);

    let mut last_motion_time = Instant::now();

    //
    // Analog devices
    //
    let pir_sensor = Input::new(peripherals.GPIO13, InputConfig::default());

    let mut i2c = I2c::new(
        peripherals.I2C0,
        Config::default().with_frequency(Rate::from_khz(400)),
    ).expect("I2C0 failed")
        .with_scl(peripherals.GPIO22)   // changed from 22
        .with_sda(peripherals.GPIO21);

    let mut last_turn_on = false;
    let mut tsl_module = TslModule::new(&mut i2c, tsl2591_driver::Config {
        integration_time: tsl2591_driver::IntegrationTime::_400Ms,
        gain: tsl2591_driver::Gain::Med,
    });

    loop {
        if !stack.is_link_up() || !stack.is_config_up() {
            Timer::after(Duration::from_secs(10)).await;
            continue;
        }
        let stats = esp_alloc::HEAP.stats();
        info!("Memory Usage: {}/{}", stats.current_usage, stats.size);

        let lux = tsl_module.get_illuminance().await.unwrap_or(0.0f32);
        info!("Ambient light: {} lux", lux);

        if pir_sensor.is_high() {
            last_motion_time = Instant::now();
        }
        
        const LUX_THRESHOLD: f32 = 30.0;

        let turn_on_condition = Instant::now().duration_since(last_motion_time) < Duration::from_secs(300) && lux < LUX_THRESHOLD;

        if turn_on_condition != last_turn_on {
            last_turn_on = turn_on_condition;
            bridge::toggle_lights(turn_on_condition);
        }

        Timer::after(Duration::from_secs(1)).await;
    }
}
