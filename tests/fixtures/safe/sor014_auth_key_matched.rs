#![no_std]
use soroban_sdk::{contract, contractimpl, Address, Env, Symbol};

#[contract]
pub struct Profile;

#[contractimpl]
impl Profile {
    pub fn set_bio(env: Env, caller: Address, target: Address, bio: Symbol) {
        caller.require_auth();
        env.storage().persistent().set(&caller, &bio);
        let _ = target;
    }
}
