//! Keeping extensions current. Everything arrives through the same verified
//! path as an install, so an update can only come from the key the extension
//! already has.

use std::time::Duration;

use gpui::Context;

use super::{Hub, Offer};
use crate::extensions::{self, Info, Staged};

/// Long enough to stay out of the way of starting up.
const FIRST_CHECK: Duration = Duration::from_secs(120);
/// Chrome's own interval.
const CHECK_EVERY: Duration = Duration::from_secs(5 * 60 * 60);

/// What a check came to: a failure is never "up to date".
fn check_note(updating: usize, failed: usize) -> String {
    let plural = |count| if count == 1 { "" } else { "s" };
    match (updating, failed) {
        (0, 0) => "Everything is up to date".to_string(),
        (0, failed) => format!("Could not update {failed} extension{}", plural(failed)),
        (updating, 0) => format!("Updating {updating} extension{}", plural(updating)),
        (updating, failed) => format!(
            "Updating {updating} extension{}, could not update {failed}",
            plural(updating)
        ),
    }
}

impl Hub {
    pub(super) fn schedule_updates(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_CHECK).await;
            loop {
                let alive = this.update(cx, |this, cx| this.check_updates(false, cx));
                if alive.is_err() {
                    return;
                }
                cx.background_executor().timer(CHECK_EVERY).await;
            }
        })
        .detach();
    }

    /// Everything installed, whichever spaces have it: an update is to the
    /// one folder they all run. The main profile's hub does all updating.
    fn installed_infos(&self) -> Vec<Info> {
        extensions::installed_dirs()
            .iter()
            .filter(|dir| !extensions::is_core(dir))
            .filter_map(|dir| extensions::info(dir).ok())
            .collect()
    }

    /// Looks for newer versions, and fetches what it finds. `by_hand` is the
    /// Check for Updates button, which says how it went.
    pub(super) fn check_updates(&mut self, by_hand: bool, cx: &mut Context<Self>) {
        if !self.is_main() {
            if let Some(main) = super::hub(cx) {
                cx.defer(move |cx| main.update(cx, |main, cx| main.check_updates(by_hand, cx)));
            }
            return;
        }
        if self.checking_updates {
            return;
        }
        // What waits for the user is left alone: fetching it again would
        // overwrite the very folder the offer is holding.
        let waiting = match &self.offer {
            Some(Offer::Update { item, .. }) => Some(item.target.clone()),
            _ => None,
        };
        let installed: Vec<_> = self
            .installed_infos()
            .iter()
            .filter(|info| Some(&info.dir) != waiting.as_ref())
            .filter_map(extensions::store_version)
            .collect();
        self.checking_updates = true;
        self.update_note = None;
        self.send_manage_state(cx);
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    let newer = extensions::check_updates(&installed)?;
                    let mut staged = Vec::new();
                    let mut failed = 0;
                    for id in newer {
                        match extensions::stage_from_store(&id) {
                            Ok(update) => staged.push(update),
                            Err(error) => {
                                log::warn!("could not update {id}: {error}");
                                failed += 1;
                            }
                        }
                    }
                    Ok::<_, String>((staged, failed))
                })
                .await;
            this.update(cx, |this, cx| this.finish_check(fetched, by_hand, cx))
                .ok();
        })
        .detach();
    }

    fn finish_check(
        &mut self,
        fetched: Result<(Vec<Staged>, usize), String>,
        by_hand: bool,
        cx: &mut Context<Self>,
    ) {
        self.checking_updates = false;
        let note = match fetched {
            Ok((staged, failed)) => {
                let note = check_note(staged.len(), failed);
                for update in staged {
                    self.take_update(update, cx);
                }
                note
            }
            Err(error) => {
                log::warn!("could not check for updates: {error}");
                "Could not check for updates".to_string()
            }
        };
        if by_hand {
            self.toast(note.clone(), cx);
        }
        self.update_note = Some(note);
        self.send_manage_state(cx);
    }

    /// Applies an update, unless it can do more than what the user agreed to.
    /// That one waits for them, as Chrome holds such an update back.
    fn take_update(&mut self, update: Staged, cx: &mut Context<Self>) {
        let installed = self
            .installed_infos()
            .into_iter()
            .find(|info| info.dir == update.target);
        // Removed while this was downloading: it stays removed.
        let Some(installed) = installed else {
            extensions::discard(&update);
            return;
        };
        let gained = extensions::new_abilities(&installed, &update.info);
        if gained.is_empty() {
            self.apply_update(update, cx);
        } else if self.offer.is_none() && installed.enabled {
            self.offer = Some(Offer::Update {
                item: update,
                gained,
            });
            cx.notify();
        } else {
            extensions::discard(&update);
        }
    }

    /// Puts an update in place. Loading over an extension makes Chromium
    /// reload it, keeping its data. One turned off stays out of Chromium, and
    /// has to be loaded when it is next turned on.
    pub(super) fn apply_update(&mut self, update: Staged, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let info = extensions::install_update(&update)?;
                    let id = if info.enabled {
                        Some(gpui_cef::extensions::load(&info.dir)?)
                    } else {
                        None
                    };
                    Ok::<_, String>((id, info))
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((Some(id), info)) => {
                        this.forget_pages_of(&id, cx);
                        // Loaded live, which makes Chromium register its
                        // worker afresh here.
                        if let Some(hash) = extensions::fingerprint(&info.dir) {
                            extensions::note_run(&info.dir, &this.key, &hash);
                        }
                        let dir = info.dir.clone();
                        this.add(id, info, cx);
                        this.restart_elsewhere(&dir, cx);
                    }
                    // Not on in the main profile.
                    Ok((None, info)) => {
                        let dir = info.dir.clone();
                        let had = this.disabled.iter().position(|d| d.info.dir == info.dir);
                        if let Some(had) = had {
                            this.disabled[had].info = info;
                        }
                        this.restart_elsewhere(&dir, cx);
                    }
                    Err(error) => log::error!("could not apply an update: {error}"),
                }
                this.send_manage_state(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_download_is_not_up_to_date() {
        assert_eq!(check_note(0, 0), "Everything is up to date");
        assert_eq!(check_note(0, 2), "Could not update 2 extensions");
        assert_eq!(check_note(1, 0), "Updating 1 extension");
        assert_eq!(
            check_note(2, 1),
            "Updating 2 extensions, could not update 1"
        );
    }
}
