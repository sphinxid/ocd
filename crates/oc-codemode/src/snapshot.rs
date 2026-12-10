//! Saving a session's state and unloading its bindings (`codemode_repl`): placeholder until the codec lands.

use std::rc::Rc;

use crate::interp::errors::JsResult;
use crate::interp::{Env, Rt};
use crate::session::{Driver, Island, SessionError, UnloadResult};

pub struct Snapshot;

impl Snapshot {
    pub fn decode(_bytes: &[u8]) -> Result<Snapshot, SessionError> {
        Err(SessionError("The session's state couldn't be restored.".into()))
    }
}

pub struct Baseline;

impl Baseline {
    pub fn take(_rt: &Rt, _global: &Env) -> Baseline {
        Baseline
    }
}

pub(crate) fn restore(_driver: &mut Driver, _snapshot: Snapshot) -> Result<(), SessionError> {
    Ok(())
}

pub(crate) fn save(_driver: &mut Driver, _max_bytes: Option<usize>) -> Result<Vec<u8>, SessionError> {
    Err(SessionError("The session's state couldn't be saved: not supported yet.".into()))
}

pub(crate) fn unload(_driver: &mut Driver, _names: Option<Vec<String>>) -> Result<UnloadResult, SessionError> {
    Ok(UnloadResult::default())
}

pub fn fault(_rt: &Rt, _island: &Rc<Island>) -> JsResult<()> {
    Err(crate::interp::errors::type_error("Unloaded session binding cannot be read without a store."))
}
