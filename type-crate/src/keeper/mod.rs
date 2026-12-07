//! Calculations and checks a keeper runs off chain before it sends a transaction, over account
//! data and plain numbers. None of this is compiled into the program.

pub mod bank;
pub mod borrow_order;
pub mod rate;
pub mod rebalance;
