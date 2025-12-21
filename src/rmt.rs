#![allow(dead_code)]

use esp_hal::{gpio::Level, rmt::PulseCode};

/// Decoded NEC command.
pub struct NecCommand {
    pub addr: u8,
    pub cmd: u8,
    /// true when the frame was a repeat (no new data).
    pub repeat: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum NecError {
    /// Missing or truncated frame.
    Data,
    /// Signal pattern/levels not matching NEC timing or structure.
    Validation,
}

/// Decode a NEC frame from a slice of `PulseCode` values captured by RMT.
/// `tick_hz` is the RMT counter frequency after the clock divider (e.g. 1_000_000 for a 1µs tick).
pub fn decode_nec(pulses: &[PulseCode], tick_hz: u32) -> Result<NecCommand, NecError> {
    // NEC timings in microseconds
    const LEAD_MARK: u32 = 9000;
    const LEAD_SPACE: u32 = 4500;
    const RPT_SPACE: u32 = 2250;
    const BIT_MARK: u32 = 560;
    const ZERO_SPACE: u32 = 560;
    const ONE_SPACE: u32 = 1690;
    const TRAIL_MARK: u32 = 560;

    // Helper to convert ticks to microseconds.
    let ticks_to_us = |ticks: u16| -> u32 {
        ((ticks as u64 * 1_000_000) / tick_hz as u64) as u32
    };

    // Helper to check timing within tolerance percent.
    let approx = |val: u32, target: u32, pct: u32| -> bool {
        let lower = target.saturating_mul(100 - pct) / 100;
        let upper = target.saturating_mul(100 + pct) / 100;
        (lower..=upper).contains(&val)
    };

    // Drop trailing end markers (length1 == 0 or length2 == 0).
    let mut iter = pulses
        .into_iter()
        .copied()
        .take_while(|p| !p.is_end_marker())
        .peekable();

    let leader = iter
        .next()
        .ok_or(NecError::Data)?;

    if leader.level1() != Level::Low || leader.level2() != Level::High {
        return Err(NecError::Validation);
    }

    let lead_mark_us = ticks_to_us(leader.length1());
    let lead_space_us = ticks_to_us(leader.length2());

    // Peek first data pulse to handle repeat detection and set unit timing.
    let first_mark_us = {
        let first_data = iter.peek().ok_or(NecError::Data)?;
        ticks_to_us(first_data.length1())
    };

    // Detect repeat frame: 9ms mark + ~2.25ms space + 560us mark
    if approx(lead_mark_us, LEAD_MARK, 30)
        && approx(lead_space_us, RPT_SPACE, 40)
        && approx(first_mark_us, BIT_MARK, 35)
    {
        return Ok(NecCommand {
            addr: 0,
            cmd: 0,
            repeat: true,
        });
    }

    // Normal leader check
    if !approx(lead_mark_us, LEAD_MARK, 30) || !approx(lead_space_us, LEAD_SPACE, 30) {
        return Err(NecError::Validation);
    }

    let bit_iter = iter.take(32)
        .take_while(|p| p.level1() == Level::Low)
        .map_while(|pulse| {
            let mark_us = ticks_to_us(pulse.length1());
            let space_us = ticks_to_us(pulse.length2());
            if !approx(mark_us, BIT_MARK, 35) {
                return None;
            }
            if approx(space_us, ZERO_SPACE, 35) {
                Some(0)
            } else if approx(space_us, ONE_SPACE, 35) {
                Some(1)
            } else {
                None
            }
        });
    
    if bit_iter.clone().count() != 32 {
        return Err(NecError::Data);
    }
        
    let bits: u32 = bit_iter
        .enumerate().fold(0, |acc, bit| {
            let (i, b) = bit;
            acc | ((b as u32) << i)
        });

    
    if !(((bits >> 24) ^ (bits >> 16)) & 0xFF == 0xFF && ((bits >> 8) ^ bits) & 0xFF == 0xFF) {
        return Err(NecError::Validation);
    }

    Ok(NecCommand {
        addr: (bits & 0xFF) as u8,
        cmd: ((bits >> 16) & 0xFF) as u8,
        repeat: false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum RemoteKey {
    Power,
    FuncOrStop,
    VolUp,
    Back,
    Pause,
    Forward,
    Down,
    VolDown,
    Up,
    Eq,
    StOrRept,
    Num0,
    Num1,
    Num2,
    Num3,
    Num4,
    Num5,
    Num6,
    Num7,
    Num8,
    Num9,
}

impl RemoteKey {
    /// Map NEC command byte (Elegoo remote) to a key.
    pub fn from_cmd(cmd: u8) -> Option<Self> {
        match cmd {
            0x45 => Some(Self::Power),
            0x47 => Some(Self::FuncOrStop),
            0x46 => Some(Self::VolUp),
            0x44 => Some(Self::Back),
            0x40 => Some(Self::Pause),
            0x43 => Some(Self::Forward),
            0x07 => Some(Self::Down),
            0x15 => Some(Self::VolDown),
            0x09 => Some(Self::Up),
            0x19 => Some(Self::Eq),
            0x0D => Some(Self::StOrRept),
            0x16 => Some(Self::Num0),
            0x0C => Some(Self::Num1),
            0x18 => Some(Self::Num2),
            0x5E => Some(Self::Num3),
            0x08 => Some(Self::Num4),
            0x1C => Some(Self::Num5),
            0x5A => Some(Self::Num6),
            0x42 => Some(Self::Num7),
            0x52 => Some(Self::Num8),
            0x4A => Some(Self::Num9),
            _ => None,
        }
    }
}