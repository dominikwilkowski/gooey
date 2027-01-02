#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod place;
mod table;
mod tables;

pub use {
	place::Place,
	table::{Argument, Found, Function, Kind, Operator, Table},
};
