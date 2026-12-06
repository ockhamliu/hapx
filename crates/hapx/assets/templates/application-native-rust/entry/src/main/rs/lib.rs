use std::sync::{LazyLock, Mutex};

use napi_derive_ohos::napi;
use napi_ohos::{bindgen_prelude::FunctionRef, Env, Error, Result};

// ArkTS registers a formatting function once at page load. Rust keeps it as a
// persistent reference and calls it from `add`: the direction is reversed
// compared to a plain export — ArkTS implements, Rust initiates.
static FORMATTER: LazyLock<Mutex<Option<FunctionRef<f64, String>>>> =
    LazyLock::new(|| Mutex::new(None));

#[napi]
pub fn register_formatter(formatter: FunctionRef<f64, String>) -> Result<()> {
    *FORMATTER
        .lock()
        .map_err(|_| Error::from_reason("formatter lock poisoned"))? = Some(formatter);
    Ok(())
}

#[napi]
pub fn add(env: Env, left: f64, right: f64) -> Result<String> {
    let formatter = {
        let slot = FORMATTER
            .lock()
            .map_err(|_| Error::from_reason("formatter lock poisoned"))?;
        slot.as_ref()
            .ok_or_else(|| Error::from_reason("call register_formatter first"))?
            .borrow_back(&env)?
    };
    // Release the lock before calling ArkTS: the callback may register a new formatter.
    // Rust-initiated call into the ArkTS formatter (`napi_call_function` under
    // the hood). This runs on the JS thread inside the export, so it can be
    // synchronous; background threads need `ThreadsafeFunction` instead.
    formatter.call(left + right)
}
