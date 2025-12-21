#![no_std]
#![feature(const_trait_impl)]
#![feature(const_index)]

extern crate alloc;

pub mod bridge;
pub mod i2c;
pub mod wifi;
pub mod rmt;

#[macro_export]
macro_rules! make_static {
    ($t:ty,$val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        let x = STATIC_CELL.uninit().write(($val));
        x
    }};
}