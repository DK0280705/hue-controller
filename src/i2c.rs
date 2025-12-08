use embassy_time::Delay;
use embedded_hal_bus::{
    i2c::{AtomicDevice, AtomicError},
    util::AtomicCell,
};
use esp_hal::{
    i2c::master::{Error, I2c},
    Blocking,
};
use static_cell::StaticCell;

// Use atomic bus, so multiple drivers can share the same I2C bus safely.
// Do not use I2c on different tasks.
pub type SharedBus<'a> = &'a AtomicCell<I2c<'static, Blocking>>;
pub type I2cDevice = AtomicDevice<'static, I2c<'static, Blocking>>;

pub trait Driver<Config, Error>: Sized {
    type Bus;

    fn init(bus: Self::Bus, config: Config) -> Result<Self, Error>;
}

pub struct Module<D, C, E> {
    driver: Option<D>,
    config: C,
    bus: SharedBus<'static>,
    _phantom: core::marker::PhantomData<E>,
}

impl<D, C, E> Module<D, C, E>
where
    D: Driver<C, E, Bus = I2cDevice>,
    C: Copy,
{
    pub fn new(bus: SharedBus<'static>, config: C) -> Self {
        Self {
            driver: None,
            config,
            bus,
            _phantom: core::marker::PhantomData,
        }
    }

    pub fn with_driver<F, R>(&mut self, mut operation: F) -> Result<R, E>
    where
        F: FnMut(&mut D) -> Result<R, E>,
    {
        self.init_driver()?;
        match operation(unsafe { self.driver.as_mut().unwrap_unchecked() }) {
            Ok(result) => Ok(result),
            Err(e) => {
                self.driver = None;
                Err(e)
            }
        }
    }

    fn init_driver(&mut self) -> Result<(), E> {
        if self.driver.is_none() {
            let driver = D::init(self.borrow_inner(), self.config)?;
            self.driver = Some(driver);
        }
        Ok(())
    }

    fn borrow_inner(&mut self) -> I2cDevice {
        AtomicDevice::new(self.bus)
    }
}

pub fn init(i2c: I2c<'static, Blocking>) -> SharedBus<'static> {
    // Initialize once and re-use the same shared bus pointer for all devices.
    static SHARED_I2C: StaticCell<AtomicCell<I2c<'static, Blocking>>> = StaticCell::new();
    SHARED_I2C.init_with(|| AtomicCell::new(i2c))
}

impl Driver<tsl2591_driver::Config, tsl2591_driver::Error<AtomicError<Error>>>
    for tsl2591_driver::Driver<I2cDevice>
{
    type Bus = I2cDevice;

    fn init(
        i2c: Self::Bus,
        config: tsl2591_driver::Config,
    ) -> Result<Self, tsl2591_driver::Error<AtomicError<Error>>> {
        let mut driver = tsl2591_driver::Driver::new(i2c, config)?;
        driver.enable(Default::default())?;
        Ok(driver)
    }
}

impl Driver<lcd1602_driver::Config, lcd1602_driver::Error<AtomicError<Error>>>
    for lcd1602_driver::Driver<I2cDevice, Delay>
{
    type Bus = I2cDevice;

    fn init(
        i2c: Self::Bus,
        config: lcd1602_driver::Config,
    ) -> Result<Self, lcd1602_driver::Error<AtomicError<Error>>> {
        lcd1602_driver::Driver::new(i2c, Delay, config)
    }
}

