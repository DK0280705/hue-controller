#![cfg_attr(not(test), no_std)]

//! Blocking embedded-hal driver for the Freenove LCD1602 I2C backpack.
//!
//! The sequences are based on the reference implementation provided by
//! <https://github.com/Freenove/Freenove_LCD_Module>. This crate exposes a
//! high-level API that works with any `embedded_hal::i2c::I2c` peripheral.

use core::cmp::min;

use embedded_hal::{delay::DelayNs, i2c::{ErrorType}};

type LcdResult<I2c, T> = Result<T, Error<<I2c as ErrorType>::Error>>;

/// Default I2C address used by most Freenove LCD backpacks.
pub const DEFAULT_ADDRESS: u8 = 0x27;

const MAX_COLS: u8 = 40;
const MAX_ROWS: u8 = 4;

const FLAG_RS: u8 = 0b0000_0001;
const FLAG_EN: u8 = 0b0000_0100;
const FLAG_BACKLIGHT: u8 = 0b0000_1000;

const LCD_CLEARDISPLAY: u8 = 0x01;
const LCD_RETURNHOME: u8 = 0x02;
const LCD_ENTRYMODESET: u8 = 0x04;
const LCD_DISPLAYCONTROL: u8 = 0x08;
const LCD_CURSORSHIFT: u8 = 0x10;
const LCD_FUNCTIONSET: u8 = 0x20;
const LCD_SETCGRAMADDR: u8 = 0x40;
const LCD_SETDDRAMADDR: u8 = 0x80;

const LCD_ENTRYLEFT: u8 = 0x02;
const LCD_ENTRYSHIFTINCREMENT: u8 = 0x01;

const LCD_DISPLAYON: u8 = 0x04;
const LCD_CURSORON: u8 = 0x02;
const LCD_BLINKON: u8 = 0x01;

const LCD_DISPLAYMOVE: u8 = 0x08;
const LCD_MOVELEFT: u8 = 0x00;
const LCD_MOVERIGHT: u8 = 0x04;

const LCD_4BITMODE: u8 = 0x00;
const LCD_2LINE: u8 = 0x08;
const LCD_1LINE: u8 = 0x00;
const LCD_5X8_DOTS: u8 = 0x00;

const DDRAM_LINE_OFFSETS: [u8; 4] = [0x00, 0x40, 0x14, 0x54];

/// Controls cursor movement and optional display shifting when new data is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryMode {
	/// When `true`, the cursor moves left-to-right (increment). Otherwise it
	/// moves right-to-left after each write.
	pub increment: bool,
	/// When `true`, shifts the entire display after a write instead of just
	/// moving the cursor.
	pub shift_display: bool,
}

impl EntryMode {
	/// Create an [`EntryMode`] with the desired direction and shift behavior.
	pub const fn new(increment: bool, shift_display: bool) -> Self {
		Self {
			increment,
			shift_display,
		}
	}

	const DEFAULT: Self = Self {
		increment: true,
		shift_display: false,
	};

	const fn bits(self) -> u8 {
		let mut bits = 0;
		if self.increment {
			bits |= LCD_ENTRYLEFT;
		}
		if self.shift_display {
			bits |= LCD_ENTRYSHIFTINCREMENT;
		}
		bits
	}
}

impl Default for EntryMode {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// Logical configuration for the LCD panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
	/// I2C device address.
	pub address: u8,
	/// Number of columns that the panel exposes.
	pub cols: u8,
	/// Number of rows (1–4) available on the module.
	pub rows: u8,
	/// Entry-mode behavior after each character write.
	pub entry_mode: EntryMode,
	/// Initial backlight state.
	pub backlight: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self::DEFAULT
	}
}

impl Config {
	/// Create a new configuration for a display of the provided size.
	pub const fn new(cols: u8, rows: u8) -> Self {
		Self {
			cols,
			rows,
			..Self::DEFAULT
		}
	}

	const DEFAULT: Self = Self {
		address: DEFAULT_ADDRESS,
		cols: 16,
		rows: 2,
		entry_mode: EntryMode::DEFAULT,
		backlight: true,
	};

	fn sanitized(mut self) -> Self {
		self.cols = self.cols.clamp(1, MAX_COLS);
		self.rows = self.rows.clamp(1, MAX_ROWS);
		self
	}
}

/// High-level errors returned by the driver.
#[derive(Debug)]
pub enum Error<I2cError> {
	/// Underlying I2C peripheral returned an error.
	Bus(I2cError),
	/// The requested cursor location is outside the configured geometry.
	OutOfBounds { col: u8, row: u8 },
	/// Only indices 0-7 are valid slots for user-defined characters.
	InvalidCustomChar(u8),
}

impl<I2cError> From<I2cError> for Error<I2cError> {
	fn from(value: I2cError) -> Self {
		Self::Bus(value)
	}
}

#[cfg(feature = "defmt")]
impl<I2cError> defmt::Format for Error<I2cError>
where
	I2cError: defmt::Format,
{
	fn format(&self, fmt: defmt::Formatter) {
		match self {
			Self::Bus(err) => defmt::write!(fmt, "Bus({})", err),
			Self::OutOfBounds { col, row } => {
				defmt::write!(fmt, "OutOfBounds(col={}, row={})", col, row)
			}
			Self::InvalidCustomChar(idx) => {
				defmt::write!(fmt, "InvalidCustomChar({})", idx)
			}
		}
	}
}

/// Blocking LCD1602 driver that owns the underlying I2C peripheral and delay provider.
pub struct Driver<I2c, Delay> {
	i2c: I2c,
	delay: Delay,
	config: Config,
	display_control: u8,
	entry_mode: u8,
	function_set: u8,
	backlight_on: bool,
}

impl<I2c, Delay> Driver<I2c, Delay>
where
	I2c: embedded_hal::i2c::I2c,
	Delay: DelayNs,
{
	/// Create and fully initialize the LCD using the provided peripherals.
	pub fn new(
		i2c: I2c,
		delay: Delay,
		config: Config,
	) -> LcdResult<I2c, Self> {
		let sanitized = config.sanitized();
		let function_set = LCD_4BITMODE
			| if sanitized.rows > 1 {
				LCD_2LINE
			} else {
				LCD_1LINE
			}
			| LCD_5X8_DOTS;
		let entry_mode = sanitized.entry_mode.bits();

		let mut lcd = Self {
			i2c,
			delay,
			config: sanitized,
			display_control: LCD_DISPLAYON,
			entry_mode,
			function_set,
			backlight_on: sanitized.backlight,
		};
		lcd.init_sequence()?;
		Ok(lcd)
	}

	/// Release ownership of the I²C peripheral and delay provider.
	pub fn free(self) -> (I2c, Delay) {
		(self.i2c, self.delay)
	}

	/// Returns the active panel configuration.
	pub fn config(&self) -> &Config {
		&self.config
	}

	/// Returns the current backlight state cached by the driver.
	pub fn backlight(&self) -> bool {
		self.backlight_on
	}

	/// Clear visible contents.
	pub fn clear(&mut self) -> LcdResult<I2c, ()> {
		self.command(LCD_CLEARDISPLAY)?;
		self.delay.delay_ms(2);
		Ok(())
	}

	/// Return the cursor to the origin (top-left corner).
	pub fn home(&mut self) -> LcdResult<I2c, ()> {
		self.command(LCD_RETURNHOME)?;
		self.delay.delay_ms(2);
		Ok(())
	}

	/// Control display blanking without mutating the cached contents.
	pub fn set_display(&mut self, enable: bool) -> LcdResult<I2c, ()> {
		if enable {
			self.display_control |= LCD_DISPLAYON;
		} else {
			self.display_control &= !LCD_DISPLAYON;
		}
		self.command(LCD_DISPLAYCONTROL | self.display_control)
	}

	/// Toggle the underline cursor.
	pub fn set_cursor_visible(
		&mut self,
		visible: bool,
	) -> LcdResult<I2c, ()> {
		if visible {
			self.display_control |= LCD_CURSORON;
		} else {
			self.display_control &= !LCD_CURSORON;
		}
		self.command(LCD_DISPLAYCONTROL | self.display_control)
	}

	/// Toggle cursor blinking.
	pub fn set_blinking(
		&mut self,
		blinking: bool,
	) -> LcdResult<I2c, ()> {
		if blinking {
			self.display_control |= LCD_BLINKON;
		} else {
			self.display_control &= !LCD_BLINKON;
		}
		self.command(LCD_DISPLAYCONTROL | self.display_control)
	}

	/// Enable or disable the LED backlight immediately.
	pub fn set_backlight(
		&mut self,
		enabled: bool,
	) -> LcdResult<I2c, ()> {
		self.backlight_on = enabled;
		// Writing with E low is enough to toggle just the backlight bit.
		self.expander_write(if enabled { FLAG_BACKLIGHT } else { 0 })
	}

	/// Move the cursor to the provided location before writing any data.
	pub fn set_cursor(
		&mut self,
		col: u8,
		row: u8,
	) -> LcdResult<I2c, ()> {
		if col >= self.config.cols || row >= self.config.rows {
			return Err(Error::OutOfBounds { col, row });
		}
		let addr = LCD_SETDDRAMADDR | (col + DDRAM_LINE_OFFSETS[row as usize]);
		self.command(addr)
	}

	/// Shift the entire display left or right without modifying DDRAM contents.
	pub fn shift_display(
		&mut self,
		direction: ShiftDirection,
	) -> LcdResult<I2c, ()> {
		let dir_bit = match direction {
			ShiftDirection::Left => LCD_MOVELEFT,
			ShiftDirection::Right => LCD_MOVERIGHT,
		};
		self.command(LCD_CURSORSHIFT | LCD_DISPLAYMOVE | dir_bit)
	}

	/// Write a single raw byte to DDRAM.
	pub fn write_char(&mut self, data: u8) -> LcdResult<I2c, ()> {
		self.write_data(data)
	}

	/// Write an ASCII string to the display, truncating at the display width if desired.
	pub fn write_str(&mut self, data: &str) -> LcdResult<I2c, ()> {
		for &byte in data.as_bytes() {
			self.write_char(byte)?;
		}
		Ok(())
	}

	/// Convenience helper to write a string starting at a specific position.
	pub fn write_line(
		&mut self,
		row: u8,
		col: u8,
		data: &str,
	) -> LcdResult<I2c, ()> {
		self.set_cursor(col, row)?;
		let available = (self.config.cols - col) as usize;
		let slice = &data.as_bytes()[..min(available, data.len())];
		for &byte in slice {
			self.write_char(byte)?;
		}
		Ok(())
	}

	/// Upload a custom 5x8 glyph into CGRAM slot (0-7).
	pub fn create_char(
		&mut self,
		slot: u8,
		map: &[u8; 8],
	) -> LcdResult<I2c, ()> {
		if slot >= 8 {
			return Err(Error::InvalidCustomChar(slot));
		}
		self.command(LCD_SETCGRAMADDR | (slot << 3))?;
		for row in map {
			self.write_data(*row & 0x1F)?;
		}
		Ok(())
	}

	fn init_sequence(&mut self) -> LcdResult<I2c, ()> {
		self.delay.delay_ms(50);

		// Minimum initialization for the backpack when power-on state is unknown.
		self.write_nibble(0x03, 0)?;
		self.delay.delay_ms(5);
		self.write_nibble(0x03, 0)?;
		self.delay.delay_us(150);
		self.write_nibble(0x03, 0)?;
		self.write_nibble(0x02, 0)?; // switch to 4-bit mode

		self.command(LCD_FUNCTIONSET | self.function_set)?;
		self.command(LCD_DISPLAYCONTROL | self.display_control)?;
		self.clear()?;
		self.command(LCD_ENTRYMODESET | self.entry_mode)?;
		self.home()?;
		Ok(())
	}

	fn command(&mut self, value: u8) -> LcdResult<I2c, ()> {
		self.send(value, 0)
	}

	fn write_data(&mut self, value: u8) -> LcdResult<I2c, ()> {
		self.send(value, FLAG_RS)
	}

	fn send(&mut self, value: u8, mode: u8) -> LcdResult<I2c, ()> {
		self.write_nibble(value >> 4, mode)?;
		self.write_nibble(value & 0x0F, mode)
	}

	fn write_nibble(
		&mut self,
		nibble: u8,
		mode: u8,
	) -> LcdResult<I2c, ()> {
		let mut data = (nibble << 4) | mode;
		if self.backlight_on {
			data |= FLAG_BACKLIGHT;
		}
		self.pulse_enable(data)
	}

	fn pulse_enable(&mut self, data: u8) -> LcdResult<I2c, ()> {
		self.expander_write(data | FLAG_EN)?;
		self.delay.delay_us(1);
		self.expander_write(data & !FLAG_EN)?;
		self.delay.delay_us(50);
		Ok(())
	}

	fn expander_write(&mut self, data: u8) -> LcdResult<I2c, ()> {
		let buf = [data];
		self
			.i2c
			.write(self.config.address, &buf)
			.map_err(Error::Bus)
	}
}

/// Directions used by [`Lcd1602::shift_display`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftDirection {
	Left,
	Right,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sanitize_limits_geometry() {
		let cfg = Config {
			cols: 80,
			rows: 8,
			..Config::default()
		};
		let sanitized = cfg.sanitized();
		assert_eq!(sanitized.cols, MAX_COLS);
		assert_eq!(sanitized.rows, MAX_ROWS);
	}

	#[test]
	fn entry_mode_bits() {
		let normal = EntryMode::default();
		assert_eq!(normal.bits(), LCD_ENTRYLEFT);

		let shifting = EntryMode::new(true, true);
		assert_eq!(shifting.bits(), LCD_ENTRYLEFT | LCD_ENTRYSHIFTINCREMENT);

		let decrement = EntryMode::new(false, false);
		assert_eq!(decrement.bits(), 0);
	}
}
