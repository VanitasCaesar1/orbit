//! Chrome's password manager, with its save prompt handed to the application.
//!
//! The password manager runs on every page as it is. What it lacks is a
//! place to ask "save this password?": that bubble belongs to a Chrome
//! window, which these browsers do not have. A CEF built with the patches in
//! `patches/cef` exports two functions for it, looked up here by name. A CEF
//! without them is fine: nothing is offered, as before.
//!
//! Only who is signing in where crosses over. The password stays in Chromium.

use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    os::unix::ffi::OsStrExt as _,
    path::Path,
    sync::{Mutex, OnceLock},
};

use crate::{PasswordAnswer, PasswordPrompt};

/// `bark_passwords_handler_t`, from CEF's `libcef/browser/embedder_passwords.h`.
#[repr(C)]
struct Handler {
    size: usize,
    on_save_prompt:
        unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char, *const c_char, c_int, c_int),
    on_prompt_gone: unsafe extern "C" fn(*mut c_void, c_int, c_int),
    user_data: *mut c_void,
}

type SetHandler = unsafe extern "C" fn(*const Handler) -> c_int;
type Answer = unsafe extern "C" fn(c_int, c_int, c_int) -> c_int;

/// `bark_passwords_answer`, once the CEF in use turned out to have it.
static ANSWER: OnceLock<Answer> = OnceLock::new();

enum Event {
    Offered(PasswordPrompt),
    Gone(i32),
}

/// What Chromium has said, by browser, waiting for the pump: it calls from
/// inside its own work, where application code must not run.
static EVENTS: Mutex<Vec<(i32, Event)>> = Mutex::new(Vec::new());

/// More than this waiting means nothing is picking them up. Prompts for
/// browsers no webview shows end here.
const MOST_WAITING: usize = 64;

fn push(browser: i32, event: Event) {
    let mut events = EVENTS.lock().unwrap_or_else(|error| error.into_inner());
    if let Event::Gone(id) = event {
        // One nobody got to see needs no taking back.
        let offered = events
            .iter()
            .position(|(_, waiting)| matches!(waiting, Event::Offered(prompt) if prompt.id == id));
        if let Some(index) = offered {
            events.remove(index);
            return;
        }
    }
    if events.len() >= MOST_WAITING {
        events.remove(0);
    }
    events.push((browser, event));
    drop(events);
    super::pump::schedule(0.);
}

unsafe extern "C" fn on_save_prompt(
    _user_data: *mut c_void,
    browser: c_int,
    id: c_int,
    origin: *const c_char,
    username: *const c_char,
    is_update: c_int,
    _is_blocklisted: c_int,
) {
    let text = |pointer: *const c_char| {
        if pointer.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated string, valid for this call.
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    };
    let prompt = PasswordPrompt {
        id,
        origin: text(origin),
        username: text(username),
        is_update: is_update != 0,
    };
    push(browser, Event::Offered(prompt));
}

unsafe extern "C" fn on_prompt_gone(_user_data: *mut c_void, browser: c_int, id: c_int) {
    push(browser, Event::Gone(id));
}

/// Looks `name` up in the framework CEF's loader opened. That was a local
/// load, so the process-wide lookup does not see into it.
pub(crate) fn symbol(framework: &Path, name: &CStr) -> Option<*mut c_void> {
    let canonical = framework.canonicalize().ok();
    let found = [Some(framework), canonical.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|path| {
            let path = CString::new(path.as_os_str().as_bytes()).ok()?;
            // SAFETY: only finds what is loaded already. The handle is never
            // closed, and the framework stays for the life of the process.
            let handle =
                unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_LAZY) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: a live handle and a NUL-terminated name.
            let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
            (!found.is_null()).then_some(found)
        });
    found
}

/// Asks the CEF in `framework` to hand its save prompts over, and says
/// whether it could. Call on the main thread, once CEF is initialized.
pub(crate) fn connect(framework: &Path) -> bool {
    let (Some(set_handler), Some(answer)) = (
        symbol(framework, c"bark_passwords_set_handler"),
        symbol(framework, c"bark_passwords_answer"),
    ) else {
        log::info!("this CEF has no password prompts to hand over");
        return false;
    };
    // SAFETY: these are the functions of those names, declared as CEF's
    // header has them.
    let (set_handler, answer) = unsafe {
        (
            std::mem::transmute::<*mut c_void, SetHandler>(set_handler),
            std::mem::transmute::<*mut c_void, Answer>(answer),
        )
    };
    let handler = Handler {
        size: std::mem::size_of::<Handler>(),
        on_save_prompt,
        on_prompt_gone,
        user_data: std::ptr::null_mut(),
    };
    // SAFETY: CEF copies the struct during the call.
    if unsafe { set_handler(&handler) } != 1 {
        log::warn!("CEF turned down the password prompt handler");
        return false;
    }
    let _ = ANSWER.set(answer);
    log::info!("password prompts come to the application");
    true
}

/// Whether the CEF in use hands its save prompts over, which is also when
/// its page of saved passwords can be opened.
pub fn connected() -> bool {
    ANSWER.get().is_some()
}

/// One page's prompt, kept from what Chromium said about its browser.
#[derive(Default)]
pub(crate) struct PasswordState {
    prompt: std::cell::RefCell<Option<PasswordPrompt>>,
}

impl PasswordState {
    pub(crate) fn prompt(&self) -> Option<PasswordPrompt> {
        self.prompt.borrow().clone()
    }

    /// Takes in what Chromium said about `browser` since the last time, and
    /// says whether the prompt changed.
    pub(crate) fn take_events(&self, browser: i32) -> bool {
        let mine = {
            let mut events = EVENTS.lock().unwrap_or_else(|error| error.into_inner());
            if events.is_empty() {
                return false;
            }
            let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *events)
                .into_iter()
                .partition(|(of, _)| *of == browser);
            *events = others;
            mine
        };
        let mut changed = false;
        for (_, event) in mine {
            let mut prompt = self.prompt.borrow_mut();
            match event {
                Event::Offered(offered) => {
                    *prompt = Some(offered);
                    changed = true;
                }
                Event::Gone(id) if prompt.as_ref().is_some_and(|prompt| prompt.id == id) => {
                    *prompt = None;
                    changed = true;
                }
                Event::Gone(_) => {}
            }
        }
        changed
    }

    /// Passes the user's answer on. A prompt that is no longer the one
    /// waiting is ignored, here and by Chromium.
    pub(crate) fn answer(&self, browser: i32, id: i32, answer: PasswordAnswer) {
        let waiting = self
            .prompt
            .borrow_mut()
            .take_if(|prompt| prompt.id == id)
            .is_some();
        if !waiting {
            return;
        }
        let code = match answer {
            PasswordAnswer::Save => 0,
            PasswordAnswer::Never => 1,
            PasswordAnswer::NotNow => 2,
            PasswordAnswer::Closed => 3,
        };
        if let Some(pass_on) = ANSWER.get() {
            // SAFETY: on the main thread, which is CEF's UI thread, with CEF
            // running: a webview exists.
            if unsafe { pass_on(browser, id, code) } != 1 {
                log::info!("password prompt {id} was no longer waiting for an answer");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(id: i32) -> Event {
        Event::Offered(PasswordPrompt {
            id,
            origin: "https://example.com".into(),
            username: "me".into(),
            is_update: false,
        })
    }

    // One test, as the queue is shared by the whole process.
    #[test]
    fn prompts_reach_their_own_browser_and_go_when_taken_back() {
        let (mine, other) = (PasswordState::default(), PasswordState::default());
        push(9001, offered(1));
        assert!(!other.take_events(9002));
        assert!(mine.take_events(9001));
        assert_eq!(mine.prompt().map(|prompt| prompt.id), Some(1));

        // Taking back another prompt changes nothing, taking back this one does.
        push(9001, Event::Gone(7));
        assert!(!mine.take_events(9001));
        push(9001, Event::Gone(1));
        assert!(mine.take_events(9001));
        assert_eq!(mine.prompt(), None);

        // One that went before anybody looked never shows.
        push(9001, offered(2));
        push(9001, Event::Gone(2));
        assert!(!mine.take_events(9001));

        // An answer for a prompt that is not waiting is dropped.
        push(9001, offered(3));
        mine.take_events(9001);
        mine.answer(9001, 2, PasswordAnswer::Save);
        assert_eq!(mine.prompt().map(|prompt| prompt.id), Some(3));
        mine.answer(9001, 3, PasswordAnswer::Closed);
        assert_eq!(mine.prompt(), None);
    }
}
