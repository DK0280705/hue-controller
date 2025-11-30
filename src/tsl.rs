use embassy_time::{Duration, Timer};
use esp_hal::{i2c::master::I2c, Blocking};
use esp_hal::i2c::master::Error as I2cError;
use defmt::{error};
use tsl2591_driver::{Config, Driver};

pub type Error<'a> = tsl2591_driver::Error<I2cError>;

pub struct TslModule<'a> {
    i2c_ptr: *mut I2c<'a, Blocking>,
    driver: Option<Driver<&'a mut I2c<'a, Blocking>>>,
    config: Config,
}

impl<'a> TslModule<'a> {
    pub fn new(i2c: &'a mut I2c<'a, Blocking>, config: Config) -> Self {
        TslModule {
            i2c_ptr: i2c as *mut _,
            driver: None,
            config,
        }
    }

    pub async fn get_illuminance(&mut self) -> Result<f32, Error<'a>> {
        self.with_driver(|driver| driver.get_illuminance()).await
    }

    pub async fn with_driver<F, R>(&mut self, mut operation: F) -> Result<R, Error<'a>>
    where
        F: FnMut(&mut Driver<&'a mut I2c<'a, Blocking>>) -> Result<R, Error<'a>>,
    {
        loop {
            if let Err(_) = self.init_driver() {
                error!("TSL2591 I2C init error, retrying");
                self.driver = None;
                Timer::after(Duration::from_secs(2)).await;
                continue;
            }

            match operation(unsafe { self.driver.as_mut().unwrap_unchecked() }) {
                Ok(result) => {
                    return Ok(result);
                }
                Err(tsl2591_driver::Error::I2cError(I2cError::AcknowledgeCheckFailed(_))) => {
                    error!("TSL2591 I2C disconnected, retrying");
                    self.driver = None;
                    Timer::after(Duration::from_secs(2)).await;
                }
                Err(err) => {
                    return Err(err);
                }
            }
        }
    }

    fn init_driver(&mut self) -> Result<(), Error<'a>> {
        if self.driver.is_none() {
            let mut driver = Driver::new(self.borrow_i2c(), self.config)?;
            driver.enable(Default::default())?;
            self.driver = Some(driver);
        }
        Ok(())
    }

    fn borrow_i2c(&mut self) -> &'a mut I2c<'a, Blocking> {
        // SAFETY: `i2c_ptr` points to the same I2C instance provided in `new` and we only
        // create a mutable reference when no driver currently borrows it.
        unsafe { &mut *self.i2c_ptr }
    }
}