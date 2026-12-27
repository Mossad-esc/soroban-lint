#![no_std]
use soroban_sdk::{contract, contractimpl};

#[contract]
pub struct Pool;

#[contractimpl]
impl Pool {
    pub fn fee_amount(amount: i128, fee_bps: i128) -> i128 {
        (amount * fee_bps) / 10_000
    }
}
