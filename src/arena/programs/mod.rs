//! A program owns exactly one match. It has no sockets, timers or database handles.
mod nightshift;

use serde_json::Value;

pub struct Outcome {
    pub winner: usize,
    pub score: [u8; 2],
    pub reason: &'static str,
}

pub trait Program: Send {
    fn input(&mut self, slot: usize, payload: Value);
    fn idle(&mut self, slot: usize);
    fn step(&mut self) -> Option<Outcome>;
    fn forfeit(&mut self, slot: usize) -> Outcome;
    fn frame(&mut self) -> Value;
}

#[derive(Clone, Copy)]
pub struct Factory {
    pub team_size: usize,
    pub tick_hz: u32,
    pub create: fn() -> Box<dyn Program>,
}

pub fn resolve(name: &str) -> Option<Factory> {
    match name {
        "nightshift-v1" => Some(nightshift::FACTORY),
        _ => None,
    }
}
