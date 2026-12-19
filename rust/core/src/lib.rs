//! Intentocracy Core, Rust port. Python reference: src/intentocracy/.
// Python-parity signatures (kwargs become positional) and nested JSON-ish types are deliberate.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]
pub mod acceptrouter;
pub mod adapters;
pub mod agentalerts;
pub mod agentrouter;
pub mod agentusage;
pub mod archmap;
pub mod autocompact;
pub mod backfill;
pub mod benchmarks;
pub mod breakers;
pub mod champions;
pub mod classify;
pub mod cli;
pub mod codectx;
pub mod codesec;
pub mod commitgate;
pub mod completion;
pub mod ctxecon;
pub mod ctxtel;
pub mod config;
pub mod context;
pub mod db;
pub mod daemon;
pub mod dbview;
pub mod drift;
pub mod economics;
pub mod error;
pub mod evalkit;
pub mod execrouter;
pub mod feed;
pub mod gates;
pub mod improve;
pub mod ingress;
pub mod intent;
pub mod interactive;
pub mod lanes;
pub mod laya_operator;
pub mod mandate;
pub mod manager;
pub mod memory;
pub mod metrics;
pub mod night;
pub mod ollaya;
pub mod orchestrator;
pub mod outadmit;
pub mod patterns;
pub mod plane;
pub mod priors;
pub mod pyrandom;
pub mod registry;
pub mod retrieval;
pub mod router;
pub mod reviewer;
pub mod routerpolicy;
pub mod routerstats;
pub mod sandbox;
pub mod security;
pub mod semantic;
pub mod service;
pub mod skillrouter;
pub mod session;
pub mod skills;
pub mod states;
pub mod swarm;
pub mod taskgraph;
pub mod titles;
pub mod uiapi;
pub mod util;
pub mod vault;
pub mod verify;
pub mod window;
pub mod workflows;
pub mod workspace;
#[cfg(test)]
mod orchestrator_tests;
#[cfg(test)]
mod runintent_tests;
#[cfg(test)]
mod routerbench;
#[cfg(test)]
mod evalkit_tests;
#[cfg(test)]
mod router_tests;
#[cfg(test)]
mod taskgraph_tests;
#[cfg(test)]
mod testutil;
