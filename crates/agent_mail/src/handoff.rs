//! Issue 102: what an inbox owes a context-overflow handoff. The dying
//! thread's unread mail is claimed and rendered into its successor's opening
//! prompt as already-registered state, so the successor neither misses it
//! nor re-reads it as fresh work; its still-armed wakes are listed so the
//! successor knows which will fire (the continuation forward moves them to
//! the successor's inbox) and can cancel the stale ones.

use super::*;

/// Bytes of one mail body carried into the handoff; a longer body is cut at
/// a char boundary and marked. The sender holds the full text.
const HANDOFF_BODY_BYTES: usize = 2_000;
/// Mails rendered in full; the rest are listed by id and sender only, so a
/// flooded inbox cannot crowd the summary out of the successor's prompt.
const HANDOFF_FULL_MAILS: usize = 12;

impl Mailroom {
    /// Removes scheduled (not yet due) rows whose id is `id` or ends with it
    /// (the short ids the CLI prints), from `names` only, so an agent can
    /// cancel its own wakes but nobody else's. Returns the removed rows.
    pub fn cancel_scheduled(&self, names: &[String], id: &str) -> Result<Vec<Envelope>> {
        let mut cancelled = Vec::new();
        for (_, path, envelope) in self.rows_matching(names, "later", id)? {
            fs::remove_file(&path).with_context(|| format!("cancel {}", path.display()))?;
            cancelled.push(envelope);
        }
        Ok(cancelled)
    }

    /// Settles claimed wakes the recipient has already handled: moves the
    /// matching `cur/` rows to `dead/`, so the stale-claim requeue stops
    /// redelivering them (katgpt-rs issue 1289). `delivering/` rows are left
    /// alone — a waiter holds those and settles them itself.
    pub fn dead_letter_claimed(&self, names: &[String], id: &str) -> Result<Vec<Envelope>> {
        let mut settled = Vec::new();
        for (name, path, envelope) in self.rows_matching(names, "cur", id)? {
            if envelope.deliver_at.is_none() {
                continue;
            }
            let dead = self.inbox(&name).join("dead");
            fs::create_dir_all(&dead).with_context(|| format!("creating {}", dead.display()))?;
            let target = dead.join(format!("{}.json", envelope.id));
            fs::rename(&path, &target)
                .with_context(|| format!("dead-lettering {}", path.display()))?;
            settled.push(envelope);
        }
        Ok(settled)
    }

    /// Rows of each inbox's `state` directory whose mail id is `id` or ends
    /// with it, as (inbox name, file, envelope).
    fn rows_matching(
        &self,
        names: &[String],
        state: &str,
        id: &str,
    ) -> Result<Vec<(String, PathBuf, Envelope)>> {
        let id = id.trim();
        if id.len() < 8 {
            bail!("give at least 8 characters of the scheduled mail id, got {id:?}");
        }
        let mut rows = Vec::new();
        for name in names {
            let Ok(entries) = fs::read_dir(self.inbox(name).join(state)) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(envelope) = read_envelopes_lenient(std::slice::from_ref(&path))
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                if envelope.id.ends_with(id) {
                    rows.push((name.clone(), path, envelope));
                }
            }
        }
        Ok(rows)
    }

    /// Claims `inbox`'s unread mail and renders it, together with the
    /// inbox's still-armed wakes, as a section for the successor's opening
    /// prompt. `None` when the inbox owes nothing. Claiming is the point: the
    /// mail now lives in the handoff, so it must not also wake the successor
    /// as new input once the inbox forwards there.
    pub fn handoff_mail_section(&self, inbox: &str) -> Result<Option<String>> {
        let names = [inbox.to_string()];
        let claimed = self.claim(&names)?;
        let armed = self.scheduled(&names);
        Ok(render_handoff_mail(&claimed, &armed))
    }
}

fn render_handoff_mail(claimed: &[Envelope], armed: &[Envelope]) -> Option<String> {
    if claimed.is_empty() && armed.is_empty() {
        return None;
    }
    let mut section = String::from("## Mail carried over from the previous thread\n\n");
    if !claimed.is_empty() {
        section.push_str(
            "These mails reached the previous thread unread and are REGISTERED in this handoff. \
             They will not be delivered again, so treat them as known state, not new input. Check \
             each against the summary above before acting; some may already be answered or \
             superseded.\n\n",
        );
        for (index, envelope) in claimed.iter().enumerate() {
            let mode = match envelope.mode {
                MailMode::Queued => String::new(),
                mode => format!(" · {}", mode.as_str()),
            };
            section.push_str(&format!(
                "- mail {} from {} at {}{mode} — REGISTERED in this handoff\n",
                envelope.id, envelope.from, envelope.sent_at
            ));
            if index >= HANDOFF_FULL_MAILS {
                continue;
            }
            let body = envelope.body.trim();
            let cut = body.floor_char_boundary(HANDOFF_BODY_BYTES);
            for line in body[..cut].lines() {
                section.push_str("  > ");
                section.push_str(line);
                section.push('\n');
            }
            if cut < body.len() {
                section.push_str("  > … (truncated; the sender has the full text)\n");
            }
        }
        if claimed.len() > HANDOFF_FULL_MAILS {
            section.push_str(&format!(
                "\n(Bodies shown for the first {HANDOFF_FULL_MAILS} of {} mails.)\n",
                claimed.len()
            ));
        }
    }
    if !armed.is_empty() {
        section.push_str(
            "\nWakes the previous thread armed are still scheduled and now deliver to you. Keep \
             the one that matches your plan; cancel stale ones with \
             `agent-mail scheduled --cancel <id>` instead of handling them when they fire:\n",
        );
        for envelope in armed {
            let due = envelope.deliver_at.as_deref().unwrap_or("?");
            let first_line = envelope.body.lines().next().unwrap_or("").trim();
            let cut = first_line.floor_char_boundary(160);
            section.push_str(&format!(
                "- wake {} due {due} from {}: {}\n",
                envelope.id,
                envelope.from,
                &first_line[..cut]
            ));
        }
    }
    Some(section)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room() -> (tempfile::TempDir, Mailroom) {
        let home = tempfile::tempdir().unwrap();
        let mailroom = Mailroom::new(home.path().to_path_buf());
        mailroom.init("amo").unwrap();
        (home, mailroom)
    }

    fn send(mailroom: &Mailroom, to: &str, body: &str, at: Option<&str>) -> Envelope {
        let address = Address::parse(&format!("{to}@amo")).unwrap();
        let mut envelope = mailroom
            .compose(&address, "peer@amo", body.to_string(), None)
            .unwrap();
        envelope.deliver_at = at.map(str::to_string);
        mailroom.send(&envelope).unwrap();
        envelope
    }

    #[test]
    fn handoff_claims_unread_mail_and_lists_armed_wakes() {
        let (_home, mailroom) = room();
        let fresh = send(&mailroom, "zed-old", "job 1234 DONE — adjudicate it", None);
        let wake = send(
            &mailroom,
            "zed-old",
            "check the cell\nsecond line",
            Some("2999-01-01T00:00:00Z"),
        );
        let section = mailroom
            .handoff_mail_section("zed-old")
            .unwrap()
            .expect("the inbox owes a section");
        assert!(section.contains(&format!("mail {} from peer@amo", fresh.id)));
        assert!(section.contains("REGISTERED in this handoff"));
        assert!(section.contains("  > job 1234 DONE — adjudicate it"));
        assert!(section.contains(&format!("wake {} due 2999-01-01T00:00:00Z", wake.id)));
        assert!(section.contains(": check the cell\n"));
        assert!(
            mailroom.peek(&["zed-old".to_string()]).is_empty(),
            "registered mail must not be delivered again"
        );
        assert_eq!(
            mailroom.scheduled(&["zed-old".to_string()]).len(),
            1,
            "armed wakes stay armed; the forward moves them to the successor"
        );
        assert_eq!(mailroom.handoff_mail_section("zed-other").unwrap(), None);
    }

    #[test]
    fn long_bodies_cut_at_a_char_boundary() {
        let body = "—".repeat(HANDOFF_BODY_BYTES);
        let envelope = Envelope {
            id: "01".into(),
            from: "peer@amo".into(),
            to: "zed-old@amo".into(),
            sent_at: "2026-12-08T00:00:00Z".into(),
            reply_to: None,
            deliver_at: None,
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body,
        };
        let section = render_handoff_mail(&[envelope], &[]).unwrap();
        assert!(section.contains("(truncated; the sender has the full text)"));
    }

    #[test]
    fn cancel_scheduled_removes_only_the_named_inboxes_matching_wake() {
        let (_home, mailroom) = room();
        let mine = send(&mailroom, "zed-me", "wake", Some("2999-01-01T00:00:00Z"));
        let keep = send(&mailroom, "zed-me", "wake 2", Some("2999-01-02T00:00:00Z"));
        let theirs = send(&mailroom, "zed-you", "wake", Some("2999-01-01T00:00:00Z"));
        let me = ["zed-me".to_string()];
        assert!(mailroom.cancel_scheduled(&me, "short").is_err());
        let suffix = &mine.id[mine.id.len() - 8..];
        let cancelled = mailroom.cancel_scheduled(&me, suffix).unwrap();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, mine.id);
        assert_eq!(mailroom.scheduled(&me).len(), 1);
        assert_eq!(mailroom.scheduled(&me)[0].id, keep.id);
        assert!(
            mailroom
                .cancel_scheduled(&me, &theirs.id)
                .unwrap()
                .is_empty(),
            "another inbox's wake is out of reach"
        );
        assert_eq!(mailroom.scheduled(&["zed-you".to_string()]).len(), 1);
    }

    /// katgpt-rs issue 1284 row 7: the shared `_any` inbox is the park home
    /// of unclaimable `*@rig` mail, and that litter had no CLI path out —
    /// the CLI guard strips implicit `_any`, so naming it explicitly must
    /// be what makes these verbs reach it. The mechanism accepts any inbox
    /// it is handed; the reach decision lives in the CLI (main.rs).
    #[test]
    fn cancel_scheduled_reaches_an_explicitly_named_any_inbox() {
        let (_home, mailroom) = room();
        // A broadcast parked in `_any/later/` (no wakeable candidate took
        // it): the litter row 7 archived by hand before this path existed.
        let litter = send(&mailroom, "_any", "fleet fyi", Some("2999-01-01T00:00:00Z"));
        let any = [crate::ANY_NAME.to_string()];
        assert_eq!(mailroom.scheduled(&any)[0].id, litter.id);
        let suffix = &litter.id[litter.id.len() - 8..];
        let cancelled = mailroom.cancel_scheduled(&any, suffix).unwrap();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, litter.id);
        assert!(
            mailroom.scheduled(&any).is_empty(),
            "the litter row is gone"
        );
    }

    #[test]
    fn dead_letter_claimed_reaches_an_explicitly_named_any_inbox() {
        let (_home, mailroom) = room();
        // A parked fyi that some reader claimed (it is now a deliver_at-
        // bearing `cur/` row in `_any`) can retire to `_any/dead/`.
        let parked = send(&mailroom, "_any", "fleet fyi", Some("2020-01-01T00:00:00Z"));
        mailroom.claim(&[crate::ANY_NAME.to_string()]).unwrap();
        let any = [crate::ANY_NAME.to_string()];
        let settled = mailroom.dead_letter_claimed(&any, &parked.id).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].id, parked.id);
        assert!(
            mailroom
                .home()
                .join("inbox")
                .join(crate::ANY_NAME)
                .join("dead")
                .join(format!("{}.json", parked.id))
                .exists(),
            "the parked row retires into the `_any` dead pile"
        );
        assert!(mailroom.scheduled_states(&any).claimed.is_empty());
    }

    #[test]
    fn dead_lettering_settles_a_claimed_wake_and_nothing_else() {
        let (_home, mailroom) = room();
        let me = ["zed-me".to_string()];
        let handled = send(&mailroom, "zed-me", "handled", Some("2020-01-01T00:00:00Z"));
        let plain = send(&mailroom, "zed-me", "plain mail", None);
        mailroom.claim(&me).unwrap();
        let armed = send(&mailroom, "zed-me", "armed", Some("2999-01-01T00:00:00Z"));

        for untouched in [&plain, &armed] {
            assert!(
                mailroom
                    .dead_letter_claimed(&me, &untouched.id)
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(mailroom.dead_letter_claimed(&me, "short").is_err());
        let settled = mailroom.dead_letter_claimed(&me, &handled.id).unwrap();
        assert_eq!(settled.len(), 1);

        let states = mailroom.scheduled_states(&me);
        assert!(states.claimed.is_empty());
        assert_eq!(states.dead[0].id, handled.id);
        assert_eq!(states.armed[0].id, armed.id);
    }
}
