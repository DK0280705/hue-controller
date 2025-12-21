#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use core::ptr::addr_of_mut;
use defmt::info;
use embassy_executor::Spawner;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Timer, with_timeout};
use esp_hal::{
    clock::CpuClock, gpio::{Input, InputConfig, Io, Level, Output, OutputConfig}, handler, i2c::master::{Config, I2c}, interrupt::software::SoftwareInterruptControl, ram, rmt::{PulseCode, Rmt, RxChannelConfig, RxChannelCreator}, time::Rate, timer::timg::TimerGroup
};
use hue_controller::{
    bridge::{self, LightState, signal},
    i2c::{self, I2cDevice, Module},
    make_static, wifi,
    rmt,
};
// Use panic handler from esp-backtrace
use esp_backtrace as _;
use esp_println as _;

extern crate alloc;
// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

static mut PANIC_PIN: Option<Output<'static>> = None;
static mut SRS_BUTTON: Option<Input<'static>> = None;
static mut PIR_SENSOR: Option<Input<'static>> = None;
static SIGNAL: Signal<CriticalSectionRawMutex, bool> = Signal::new();

struct Modules {
    tsl_module: Module<
        tsl2591_driver::Driver<I2cDevice>,
        tsl2591_driver::Config,
        tsl2591_driver::Error<embedded_hal_bus::i2c::AtomicError<esp_hal::i2c::master::Error>>,
    >,
    lcd_module: Module<
        lcd1602_driver::Driver<I2cDevice, embassy_time::Delay>,
        lcd1602_driver::Config,
        lcd1602_driver::Error<embedded_hal_bus::i2c::AtomicError<esp_hal::i2c::master::Error>>,
    >,
}

#[allow(dead_code)]
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn custom_pre_backtrace() {
    // Turn on panic LED
    if let Some(led) = unsafe { (*addr_of_mut!(PANIC_PIN)).as_mut() } {
        led.set_high();
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::_80MHz));

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 64 * 1024);

    unsafe {
        PANIC_PIN = Some(Output::new(
            peripherals.GPIO2,
            Level::Low,
            OutputConfig::default(),
        ));
    }

    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    let stack = wifi::init(&spawner, peripherals.WIFI).expect("WifiInitialization");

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
        reqwless::client::HttpClient<
            'static,
            embassy_net::tcp::client::TcpClient<'static, 1, 4096, 4096>,
            embassy_net::dns::DnsSocket<'static>,
        >,
        reqwless::client::HttpClient::new_with_tls(tcp_client, dns_socket, tls_config)
    );

    bridge::init(&spawner, http_client, stack);

    let mut io = Io::new(peripherals.IO_MUX);
    io.set_interrupt_handler(interrupt_handler);
    // Serious button
    let mut srs_button = Input::new(peripherals.GPIO16, InputConfig::default().with_pull(esp_hal::gpio::Pull::Up));
    srs_button.listen(esp_hal::gpio::Event::RisingEdge);

    let mut pir_sensor = Input::new(peripherals.GPIO13, InputConfig::default());
    pir_sensor.listen(esp_hal::gpio::Event::RisingEdge);

    let rmt = Rmt::new(peripherals.RMT, Rate::from_mhz(80))
        .expect("RMTInit")
        .into_async();

    // Set RMT tick to ~1us so NEC durations (560us, 1690us, 9ms) fit in u16 lengths.
    // Add a small glitch filter and an idle timeout to terminate a frame.
    let rx_config = RxChannelConfig::default()
        .with_clk_divider(80) // 80MHz / 80 ≈ 1MHz tick => 1us per tick
        .with_filter_threshold(200) // ignore pulses shorter than 200us
        .with_idle_threshold(20_000); // end frame after 20ms idle

    let mut rx_channel = rmt.channel0.configure_rx(&rx_config)
        .expect("RMTChannelConfig")
        .with_pin(peripherals.GPIO18);

    unsafe {
        SRS_BUTTON = Some(srs_button);
        PIR_SENSOR = Some(pir_sensor);
    }

    let i2c = I2c::new(
        peripherals.I2C0,
        Config::default().with_frequency(Rate::from_khz(400)),
    )
    .expect("I2CInit")
    .with_scl(peripherals.GPIO22)
    .with_sda(peripherals.GPIO21);

    let shared_bus = i2c::init(i2c);

    let tsl_module = Module::<
        tsl2591_driver::Driver<I2cDevice>,
        tsl2591_driver::Config,
        tsl2591_driver::Error<embedded_hal_bus::i2c::AtomicError<esp_hal::i2c::master::Error>>,
    >::new(
        shared_bus,
        tsl2591_driver::Config {
            integration_time: tsl2591_driver::IntegrationTime::_400Ms,
            gain: tsl2591_driver::Gain::Med,
        },
    );

    let lcd_module = Module::<
        lcd1602_driver::Driver<I2cDevice, embassy_time::Delay>,
        lcd1602_driver::Config,
        lcd1602_driver::Error<embedded_hal_bus::i2c::AtomicError<esp_hal::i2c::master::Error>>,
    >::new(
        shared_bus,
        lcd1602_driver::Config::default(),
    );

    use static_cell::StaticCell;
    use esp_hal::system::Stack;
    static APP_CORE_STACK: StaticCell<Stack<8192>> = StaticCell::new();
    let app_core_stack = APP_CORE_STACK.init(Stack::new());
    esp_rtos::start_second_core(
        peripherals.CPU_CTRL,
        sw_int.software_interrupt1,
        app_core_stack,
        move || {
            use esp_rtos::embassy::Executor;
            static EXECUTOR: static_cell::StaticCell<Executor> = static_cell::StaticCell::new();
            let executor = EXECUTOR.init(Executor::new());
            executor.run(|spawner| {
                spawner.spawn(app_task(Modules {
                    tsl_module,
                    lcd_module,
                })).expect("AppTask");
            });
        }
    );

    let mut data = [PulseCode::default(); 48];

    loop {
        rx_channel.receive(&mut data).await.ok();
        match rmt::decode_nec(&data, 1_000_000) {
            Ok(frame) => {
                let Some(key) = rmt::RemoteKey::from_cmd(frame.cmd) else {
                    continue;
                };
                info!("IR key: {:?}", key);
                match key {
                    rmt::RemoteKey::Num1 => {
                        signal(bridge::SignalCommand::ChangeScene(0));
                    }
                    rmt::RemoteKey::Num2 => {
                        signal(bridge::SignalCommand::ChangeScene(1));
                    }
                    rmt::RemoteKey::Num3 => {
                        signal(bridge::SignalCommand::ChangeScene(2));
                    }
                    rmt::RemoteKey::Num4 => {
                        signal(bridge::SignalCommand::ChangeScene(3));
                    }
                    rmt::RemoteKey::Num5 => {
                        signal(bridge::SignalCommand::ChangeScene(4));
                    }
                    rmt::RemoteKey::Num6 => {
                        signal(bridge::SignalCommand::ChangeScene(5));
                    }
                    rmt::RemoteKey::Num7 => {
                        signal(bridge::SignalCommand::ChangeScene(6));
                    }
                    rmt::RemoteKey::Num8 => {
                        signal(bridge::SignalCommand::ChangeScene(7));
                    }
                    rmt::RemoteKey::Num9 => {
                        signal(bridge::SignalCommand::ChangeScene(8));
                    }
                    _ => {}
                }
            }
            Err(e) => info!("IR decode error: {}", e),
        }
    }
}

#[embassy_executor::task]
async fn app_task(mut ctx: Modules) -> ! {
    let mut last_light_state = LightState::Off;
    let mut minutes_tick: u32 = 0;

    loop {
        match with_timeout(Duration::from_secs(60), SIGNAL.wait()).await  {
            Ok(is_srs) => {
                if minutes_tick > 0 {
                    ctx.tsl_module.with_driver(|driver| driver.enable(Default::default())).ok();
                    ctx.lcd_module.with_driver(|driver| driver.set_backlight(true)).ok();
                    minutes_tick = 0;
                };

                loop {
                    if wifi::is_connected() {
                        ctx.lcd_module.with_driver(|driver| {
                            driver.write_line(0, 0, "WifiDisconnected")
                        }).ok();
                        break;
                    }
                    Timer::after(Duration::from_secs(1)).await;
                }

                let lux = ctx
                    .tsl_module
                    .with_driver(|driver| driver.get_illuminance())
                    .unwrap_or(0.0f32);
                info!("Ambient light: {} lux", lux); 

                let is_gloomy = lux < 20.0;
                let is_bright = lux > 40.0;

                if let Some(desired_state) = match (is_bright, is_gloomy) {
                    (true, _) => Some(LightState::Off),
                    (_, true) => Some(LightState::On),
                    _ => None,
                } {
                    if is_srs || desired_state != last_light_state {
                        signal(bridge::SignalCommand::ToggleLights(desired_state));
                        last_light_state = desired_state;
                    }
                }

                ctx.lcd_module.with_driver(|driver| {
                    use core::fmt::Write;
                    use serde_json_core::heapless::String;
                    
                    let mut line1_buf: String<16> = String::new();
                    write!(line1_buf, "Lights {}", last_light_state).unwrap();
                    
                    driver.clear()?;
                    driver.write_line(1, 0, &line1_buf)
                }).ok();
            },
            Err(_) => {
                match minutes_tick {
                    0 => {
                        ctx.lcd_module.with_driver(|driver| driver.set_backlight(false)).ok();
                        ctx.tsl_module.with_driver(|driver| driver.disable()).ok();
                    }
                    n if n >= 30 => { // After 10 minutes of inactivity, turn off lights
                        if last_light_state != LightState::Off {
                            signal(bridge::SignalCommand::ToggleLights(LightState::Off));
                            last_light_state = LightState::Off;
                        }
                    }
                    _ => {}
                }
                minutes_tick += 1;
            }
        }; 
    }
}


#[handler]
#[ram]
fn interrupt_handler() {
    if let Some(button) = unsafe { (*addr_of_mut!(SRS_BUTTON)).as_mut() } {
        if button.is_interrupt_set() {
            info!("SRS Button Pressed");
            button.clear_interrupt();
            SIGNAL.signal(true);
        }
    }

    if let Some(pir) = unsafe { (*addr_of_mut!(PIR_SENSOR)).as_mut() } {
        if pir.is_interrupt_set() {
            info!("PIR Motion Detected");
            pir.clear_interrupt();
            SIGNAL.signal(false);
        }
    }
}