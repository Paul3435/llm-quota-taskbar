//! Thread-safe shared state + event-driven Condvar wakeups for worker threads.

use crate::config::Config;
use crate::model::{Provider, ProviderUsage};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Default, Debug)]
pub struct ProviderSnapshot {
    pub usage: Option<ProviderUsage>,
    pub error: Option<String>,
    pub last_ok_epoch: Option<i64>,
    pub fetching: bool,
}

#[derive(Clone, Debug)]
pub struct AppSnapshot {
    pub claude: ProviderSnapshot,
    pub google: ProviderSnapshot,
    pub chatgpt: ProviderSnapshot,
    pub config: Config,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            claude: ProviderSnapshot::default(),
            google: ProviderSnapshot::default(),
            chatgpt: ProviderSnapshot::default(),
            config: Config::default(),
        }
    }
}

pub struct WakeSignal {
    mu: Mutex<u64>,
    cv: Condvar,
}

impl WakeSignal {
    pub fn new() -> Self {
        Self {
            mu: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    pub fn notify(&self) {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Blocks until `timeout` elapses OR `notify()` is called with a newer generation.
    /// Returns `true` if woken early by a manual refresh.
    pub fn wait_or_timeout(&self, seen_gen: &mut u64, timeout: Duration) -> bool {
        let g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if *g != *seen_gen {
            *seen_gen = *g;
            return true;
        }
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |cur| *cur == *seen_gen)
            .unwrap_or_else(|e| e.into_inner());
        if *g != *seen_gen {
            *seen_gen = *g;
            true
        } else {
            false
        }
    }
}

pub struct Shared {
    pub data: Mutex<AppSnapshot>,
    pub wake_claude: WakeSignal,
    pub wake_google: WakeSignal,
    pub wake_chatgpt: WakeSignal,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

pub fn init(config: Config) {
    let _ = SHARED.set(Shared {
        data: Mutex::new(AppSnapshot {
            claude: ProviderSnapshot::default(),
            google: ProviderSnapshot::default(),
            chatgpt: ProviderSnapshot::default(),
            config,
        }),
        wake_claude: WakeSignal::new(),
        wake_google: WakeSignal::new(),
        wake_chatgpt: WakeSignal::new(),
    });
}

pub fn shared() -> &'static Shared {
    SHARED.get_or_init(|| Shared {
        data: Mutex::new(AppSnapshot::default()),
        wake_claude: WakeSignal::new(),
        wake_google: WakeSignal::new(),
        wake_chatgpt: WakeSignal::new(),
    })
}

pub fn snapshot() -> AppSnapshot {
    shared()
        .data
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn with_state<R>(f: impl FnOnce(&mut AppSnapshot) -> R) -> R {
    let mut g = shared().data.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

pub fn set_fetching(provider: Provider, fetching: bool) {
    with_state(|s| match provider {
        Provider::Claude => s.claude.fetching = fetching,
        Provider::Google => s.google.fetching = fetching,
        Provider::ChatGpt => s.chatgpt.fetching = fetching,
    });
}

pub fn update_ok(provider: Provider, usage: ProviderUsage, now_epoch: i64) {
    with_state(|s| {
        let p = match provider {
            Provider::Claude => &mut s.claude,
            Provider::Google => &mut s.google,
            Provider::ChatGpt => &mut s.chatgpt,
        };
        p.usage = Some(usage);
        p.error = None;
        p.last_ok_epoch = Some(now_epoch);
        p.fetching = false;
    });
}

pub fn update_err(provider: Provider, err: String) {
    with_state(|s| {
        let p = match provider {
            Provider::Claude => &mut s.claude,
            Provider::Google => &mut s.google,
            Provider::ChatGpt => &mut s.chatgpt,
        };
        p.error = Some(err);
        p.fetching = false;
    });
}
