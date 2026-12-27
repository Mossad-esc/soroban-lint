#![no_std]
use soroban_sdk::{contract, contractimpl, symbol_short, Address, Env};

#[contract]
pub struct Token;

#[contractimpl]
impl Token {
    pub fn set_fee(env: Env, admin: Address, fee: i128) {
        admin.require_auth();
        env.storage().instance().set(&symbol_short!("FEE"), &fee);
    }
}
