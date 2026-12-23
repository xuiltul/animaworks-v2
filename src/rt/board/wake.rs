//! Port of v1 `core/tasks/wake.py`: process-local wake callback registry.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

fn handlers() -> &'static Mutex<HashMap<String, WakeFn>> {
    static HANDLERS: OnceLock<Mutex<HashMap<String, WakeFn>>> = OnceLock::new();
    HANDLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// v1 `register_wake`: installing twice replaces the previous callback.
pub fn register_wake(anima_name: &str, callback: WakeFn) {
    if let Ok(mut guard) = handlers().lock() {
        guard.insert(anima_name.to_string(), callback);
    }
}

/// v1 `unregister_wake`: with a callback, removes it only when still current.
pub fn unregister_wake(anima_name: &str, callback: Option<&WakeFn>) {
    if let Ok(mut guard) = handlers().lock() {
        let remove = match callback {
            None => true,
            Some(callback) => guard
                .get(anima_name)
                .is_some_and(|current| Arc::ptr_eq(current, callback)),
        };
        if remove {
            guard.remove(anima_name);
        }
    }
}

/// v1 `request_wake`: invoke the registered callback, swallowing panics.
pub fn request_wake(anima_name: &str) -> bool {
    let callback = handlers()
        .lock()
        .ok()
        .and_then(|guard| guard.get(anima_name).cloned());
    let Some(callback) = callback else {
        return false;
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
    true
}
