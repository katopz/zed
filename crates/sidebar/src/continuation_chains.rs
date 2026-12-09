//! Fork-owned: threads linked by `continued_from_session_id` (auto_prompt
//! summary handoffs) render as one collapsible group headed by its top-ranked
//! member ([`member_tier`], then recency), instead of flat rows with
//! `from`/`to` chips.

use super::*;

/// How a thread row takes part in a continuation chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationRow {
    /// The top-ranked thread of a chain; the other members fold under it.
    Head {
        /// Identifies the chain across rebuilds so the fold state survives.
        /// This is the thread the parent walk terminates at (the one no
        /// continuation links from), not a position anchor: the chain sorts
        /// by its head's keys so the row moves as the chain's top-ranked
        /// thread does.
        root: ThreadId,
        /// The other members, in [`member_tier`]-then-recency order.
        earlier: Vec<ThreadId>,
        expanded: bool,
    },
    /// A non-head member shown indented under its head.
    Child,
}

/// How much a thread folded under a chain head must surface on the head:
/// work in flight, then a thread parked on a wake. An error ranks with
/// completed — it is how a thread's last turn ended, not work — and an older
/// chain member never runs another turn (its continuation took over), so
/// folding it up put a permanent red x on a healthy head (issue 092). Unlike
/// [`AgentThreadStatus::urgency`] this ranks a parked thread above an idle
/// one: on a folded chain, "one of these is waiting on a wake" is worth
/// showing, while in the sort order it must not lift the chain.
pub(crate) fn rollup_rank(status: AgentThreadStatus) -> u8 {
    match status {
        AgentThreadStatus::WaitingForConfirmation => 4,
        AgentThreadStatus::Running => 3,
        AgentThreadStatus::Unconfirmed => 2,
        AgentThreadStatus::Waiting => 1,
        AgentThreadStatus::Completed | AgentThreadStatus::Error => 0,
    }
}

/// The status a collapsed head shows for its whole chain: the head's own,
/// upgraded when a hidden thread has work in flight that needs attention more
/// (so folding never hides work — but a hidden thread's historical error is
/// not work, and stays on its own row).
pub(crate) fn chain_status(
    head: AgentThreadStatus,
    hidden: impl IntoIterator<Item = AgentThreadStatus>,
) -> AgentThreadStatus {
    hidden.into_iter().fold(head, |shown, status| {
        match rollup_rank(status) > rollup_rank(shown) {
            true => status,
            false => shown,
        }
    })
}

/// Ordering tier of a chain member, lower first: drafts (as in the list
/// sort), then by state — running or awaiting the user, parked on a scheduled
/// wake or mail, then inactive — and inside each state pinned before unpinned.
/// The head is the first member, so a folded chain is headed by the thread
/// whose state its row shows: a working continuation takes the head from a
/// pinned member that went idle or errored, rather than hiding under it while
/// the rollup paints the idle member as running (issue 099).
pub(crate) fn member_tier(is_draft: bool, pinned: bool, status: AgentThreadStatus) -> u8 {
    if is_draft {
        return 0;
    }
    let state = match status {
        AgentThreadStatus::WaitingForConfirmation
        | AgentThreadStatus::Running
        | AgentThreadStatus::Unconfirmed => 0,
        AgentThreadStatus::Waiting => 1,
        AgentThreadStatus::Completed | AgentThreadStatus::Error => 2,
    };
    1 + state * 2 + u8::from(!pinned)
}

fn thread_member_tier(thread: &ThreadEntry) -> u8 {
    member_tier(
        thread.draft.is_some(),
        thread.metadata.pinned,
        thread.status,
    )
}

/// Recency key inside a tier, newest first: pinned members order by when they
/// were pinned (as pinned rows do in the top-level list), every other member
/// by its display time. Without this, a just-pinned old member sorted below
/// older pins that had more recent activity.
pub(crate) fn member_recency(metadata: &ThreadMetadata) -> DateTime<Utc> {
    match metadata.pinned {
        true => Sidebar::thread_pin_time(metadata),
        false => Sidebar::thread_display_time(metadata),
    }
}

/// One continuation chain as a single sortable unit, represented by its
/// top-ranked member (the head the list renders).
pub(crate) struct ChainUnit {
    pub head: Arc<ThreadEntry>,
    /// The other members, in [`member_tier`]-then-recency order.
    pub children: Vec<Arc<ThreadEntry>>,
    /// The thread the parent walk terminates at; identifies the chain.
    pub root_id: ThreadId,
}

impl ChainUnit {
    fn members(&self) -> impl Iterator<Item = &Arc<ThreadEntry>> {
        std::iter::once(&self.head).chain(&self.children)
    }

    /// A chain holds its pinned slot while any member is pinned, so a working
    /// continuation heading it doesn't drop the chain out of the pinned tier.
    pub(crate) fn pinned(&self) -> bool {
        self.members().any(|member| member.metadata.pinned)
    }

    /// The latest pin among the chain's pinned members.
    pub(crate) fn pin_time(&self) -> Option<DateTime<Utc>> {
        self.members()
            .filter(|member| member.metadata.pinned)
            .map(|member| Sidebar::thread_pin_time(&member.metadata))
            .max()
    }

    /// The status the chain's row shows: the head's own, upgraded when a
    /// hidden thread needs attention more (so folding never hides work).
    pub(crate) fn status(&self) -> AgentThreadStatus {
        chain_status(
            self.head.status,
            self.children.iter().map(|child| child.status),
        )
    }
}

/// Groups `threads` into chain units by `continued_from_session_id` links.
/// Order-independent: membership comes from session ids alone, so callers can
/// sort the resulting units afterwards without changing who belongs where.
pub(crate) fn compute_chain_units(threads: Vec<Arc<ThreadEntry>>) -> Vec<ChainUnit> {
    let session_index: HashMap<&acp::SessionId, usize> = threads
        .iter()
        .enumerate()
        .filter_map(|(ix, thread)| thread.metadata.session_id.as_ref().map(|id| (id, ix)))
        .collect();
    let parent = |ix: usize| -> Option<usize> {
        let from = threads[ix].metadata.continued_from_session_id.as_ref()?;
        session_index
            .get(from)
            .copied()
            .filter(|parent| *parent != ix)
    };
    let roots: Vec<usize> = (0..threads.len())
        .map(|ix| {
            let mut current = ix;
            // Bounded walk: a corrupt link cycle must not hang the sidebar.
            for _ in 0..threads.len() {
                match parent(current) {
                    Some(next) => current = next,
                    None => break,
                }
            }
            current
        })
        .collect();
    let mut members: HashMap<usize, Vec<usize>> = HashMap::default();
    for (ix, &root) in roots.iter().enumerate() {
        members.entry(root).or_default().push(ix);
    }

    let mut units = Vec::new();
    for (root_ix, group) in members {
        let root_id = threads[root_ix].metadata.thread_id;
        let mut threads: Vec<Arc<ThreadEntry>> = group
            .into_iter()
            .map(|member| threads[member].clone())
            .collect();
        threads.sort_by(|left, right| {
            thread_member_tier(left)
                .cmp(&thread_member_tier(right))
                .then_with(|| member_recency(&right.metadata).cmp(&member_recency(&left.metadata)))
        });
        let mut threads = threads.into_iter();
        let Some(head) = threads.next() else {
            continue;
        };
        units.push(ChainUnit {
            head,
            children: threads.collect(),
            root_id,
        });
    }
    units
}

/// Emits one chain unit into the list: the head row carries the chain role,
/// and children either show indented (expanded) or fold away (hidden). A chain
/// is expanded when `expanded` says so, else when `active` is one of its
/// non-head members (so the active row never hides).
pub(crate) fn emit_chain_unit(
    unit: ChainUnit,
    visible: &mut Vec<ListEntry>,
    hidden: &mut Vec<Arc<ThreadEntry>>,
    roles: &mut Vec<(ThreadId, ContinuationRow)>,
    expanded: &HashMap<ThreadId, bool>,
    active: Option<ThreadId>,
    force_expanded: bool,
) {
    let ChainUnit {
        head,
        children,
        root_id,
    } = unit;
    if !children.is_empty() {
        let is_expanded = force_expanded
            || expanded.get(&root_id).copied().unwrap_or_else(|| {
                active.is_some_and(|active| {
                    children
                        .iter()
                        .any(|child| child.metadata.thread_id == active)
                })
            });
        roles.push((
            head.metadata.thread_id,
            ContinuationRow::Head {
                root: root_id,
                earlier: children
                    .iter()
                    .map(|child| child.metadata.thread_id)
                    .collect(),
                expanded: is_expanded,
            },
        ));
        visible.push(ListEntry::Thread(head));
        for child in children {
            roles.push((child.metadata.thread_id, ContinuationRow::Child));
            match is_expanded {
                true => visible.push(ListEntry::Thread(child)),
                false => hidden.push(child),
            }
        }
    } else {
        visible.push(ListEntry::Thread(head));
    }
}

/// Per-rebuild inputs and outputs of chain grouping, shared by every project group.
pub(crate) struct ChainLayout<'a> {
    pub expanded: &'a HashMap<ThreadId, bool>,
    pub active: Option<ThreadId>,
    pub force_expanded: bool,
    pub rows: &'a mut HashMap<ThreadId, ContinuationRow>,
    pub hidden: &'a mut HashMap<ThreadId, Arc<ThreadEntry>>,
}
