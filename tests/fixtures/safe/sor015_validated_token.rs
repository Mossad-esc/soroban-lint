#![no_std]
use soroban_sdk::{contract, contractimpl, symbol_short, token, Address, Env};

#[contract]
pub struct Vault;

#[contractimpl]
impl Vault {
    pub fn deposit(env: Env, from: Address, token: Address, amount: i128) {
        from.require_auth();
        let allowed: Address = env.storage().instance().get(&symbol_short!("TOK")).unwrap();
        if token != allowed {
            panic!("invalid token");
        }
        let client = token::Client::new(&env, &token);
        client.transfer(&from, &env.current_contract_address(), &amount);
    }
}
