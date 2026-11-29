//! Chat-command permission gate.
//!
//! Chat commands split into two classes:
//!
//! - **read-only** (`!help`, `!np`, `!queue`): open to everyone who can
//!   type in the bot's channel;
//! - **control** (`!play`, `!radio`, `!stop`, `!pause`, `!resume`,
//!   `!skip`, `!prev`, `!vol`): the invoker must satisfy the bot's
//!   [`ChatCommandPolicy`].
//!
//! The invoker's server groups come from the hearing client's own
//! connection book (`Client::server_groups`, kept current by the
//! server's `notifyclientservergroupadded/removed`), read when the line
//! is extracted from the event stream. No query is sent per message.
//!
//! The panel's REST controls never pass through here, so a panel admin
//! can always drive the bot and change its policy.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

pub use ts6_manager_shared::music_bots::{ChatCommandPolicy, DEFAULT_CHAT_COMMAND_POLICY};

/// A bot's live policy. The panel swaps the value in place
/// (`BotCommand::SetCommandPolicy`); the next chat line reads it.
pub type PolicyCell = Arc<RwLock<ChatCommandPolicy>>;

pub fn policy_cell(policy: ChatCommandPolicy) -> PolicyCell {
    Arc::new(RwLock::new(policy))
}

/// Read a cell. A poisoned lock still holds a whole value.
pub fn read_policy(cell: &PolicyCell) -> ChatCommandPolicy {
    cell.read().unwrap_or_else(|err| err.into_inner()).clone()
}

/// What the hearing client's book says about the person who typed a
/// line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// Server group ids the invoker is a member of.
    pub server_groups: BTreeSet<u64>,
    /// The server's default (guest) group,
    /// `virtualserver_default_server_group`.
    pub guest_group: u64,
}

impl Caller {
    /// Read `client`'s groups out of a connection book. `None` when the
    /// client is not on that book's client list.
    pub fn from_book(book: &tsclientlib::data::Connection, client: u16) -> Option<Self> {
        let entry = book.clients.get(&tsclientlib::ClientId(client))?;
        Some(Self {
            server_groups: entry.server_groups.iter().map(|g| g.0).collect(),
            guest_group: book.server.default_server_group.0,
        })
    }
}

/// Why a control command was refused. [`Denial::reply`] is the one-line
/// chat answer, so the invoker learns why and what to ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// `Groups { [] }`: chat control is off for this bot.
    ChatControlOff,
    /// `Registered`: the invoker has only the server's default group.
    GuestOnly,
    /// `Groups { ids }`: the invoker is in none of `ids`.
    NotInGroups { allowed: Vec<u64> },
    /// The hearing client could not see the invoker's groups (not on its
    /// client list yet). Refused rather than guessed.
    UnknownCaller,
    /// Summon only: the saved bots on this server have different
    /// policies and none of them lets the invoker in.
    NoBotAllows,
}

impl Denial {
    /// The chat answer for a refused `!{verb}`. It must never parse as a
    /// command: another saved bot in the same channel reads this line, and
    /// a reply that began with `!stop` would be refused again (a reply
    /// loop between bots) or, by a bot that allows it, obeyed.
    pub fn reply(&self, verb: &str) -> String {
        format!("Refused !{verb}: {}", self.reason())
    }

    /// Why, and what to ask for, in one sentence or two.
    pub fn reason(&self) -> String {
        match self {
            Denial::ChatControlOff => "chat control is turned off for this bot. An admin can allow server groups on the bot's page in the panel.".to_string(),
            Denial::GuestOnly => {
                "guests cannot control this bot. Ask a server admin for a server group.".to_string()
            }
            Denial::NotInGroups { allowed } => format!(
                "only members of server group{} {} can control this bot. Ask a server admin to add you, or to change the bot's allowed groups in the panel.",
                if allowed.len() == 1 { "" } else { "s" },
                allowed
                    .iter()
                    .map(|id| format!("#{id}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Denial::UnknownCaller => {
                "I cannot see your server groups yet. Try again in a moment.".to_string()
            }
            Denial::NoBotAllows => {
                "your server groups may not control the music bots on this server.".to_string()
            }
        }
    }
}

/// May `caller` use control commands under `policy`?
pub fn may_control(policy: &ChatCommandPolicy, caller: Option<&Caller>) -> Result<(), Denial> {
    match policy {
        ChatCommandPolicy::Everyone => Ok(()),
        ChatCommandPolicy::Registered => {
            let caller = caller.ok_or(Denial::UnknownCaller)?;
            if caller
                .server_groups
                .iter()
                .any(|group| *group != caller.guest_group)
            {
                Ok(())
            } else {
                Err(Denial::GuestOnly)
            }
        }
        ChatCommandPolicy::Groups { server_group_ids } => {
            if server_group_ids.is_empty() {
                return Err(Denial::ChatControlOff);
            }
            let caller = caller.ok_or(Denial::UnknownCaller)?;
            if server_group_ids
                .iter()
                .any(|id| caller.server_groups.contains(id))
            {
                Ok(())
            } else {
                Err(Denial::NotInGroups {
                    allowed: server_group_ids.clone(),
                })
            }
        }
    }
}

/// Summon gate: a caller any of `policies` admits may summon and drive
/// a summon client. No saved bot on the server (an empty slice) falls
/// back to [`DEFAULT_CHAT_COMMAND_POLICY`].
///
/// When every policy is the same the denial is that policy's own, so
/// the reply names the groups; otherwise it is [`Denial::NoBotAllows`].
pub fn may_control_any(
    policies: &[ChatCommandPolicy],
    caller: Option<&Caller>,
) -> Result<(), Denial> {
    let Some(first) = policies.first() else {
        return may_control(&DEFAULT_CHAT_COMMAND_POLICY, caller);
    };
    let mut first_denial = None;
    for policy in policies {
        match may_control(policy, caller) {
            Ok(()) => return Ok(()),
            Err(denial) => {
                first_denial.get_or_insert(denial);
            }
        }
    }
    if policies.iter().all(|policy| policy == first) {
        Err(first_denial.unwrap_or(Denial::NoBotAllows))
    } else {
        Err(Denial::NoBotAllows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST: u64 = 8;

    fn caller(groups: &[u64]) -> Caller {
        Caller {
            server_groups: groups.iter().copied().collect(),
            guest_group: GUEST,
        }
    }

    fn groups(ids: &[u64]) -> ChatCommandPolicy {
        ChatCommandPolicy::Groups {
            server_group_ids: ids.to_vec(),
        }
    }

    #[test]
    fn everyone_admits_even_an_unseen_caller() {
        assert_eq!(may_control(&ChatCommandPolicy::Everyone, None), Ok(()));
        assert_eq!(
            may_control(&ChatCommandPolicy::Everyone, Some(&caller(&[GUEST]))),
            Ok(())
        );
    }

    #[test]
    fn registered_refuses_guests_and_admits_any_other_group() {
        let p = ChatCommandPolicy::Registered;
        assert_eq!(
            may_control(&p, Some(&caller(&[GUEST]))),
            Err(Denial::GuestOnly)
        );
        assert_eq!(may_control(&p, Some(&caller(&[]))), Err(Denial::GuestOnly));
        // A server admin (6 on a stock server) is never locked out.
        assert_eq!(may_control(&p, Some(&caller(&[6]))), Ok(()));
        assert_eq!(may_control(&p, Some(&caller(&[GUEST, 12]))), Ok(()));
        assert_eq!(may_control(&p, None), Err(Denial::UnknownCaller));
    }

    #[test]
    fn groups_needs_one_listed_group() {
        let p = groups(&[6, 9]);
        assert_eq!(may_control(&p, Some(&caller(&[9]))), Ok(()));
        assert_eq!(
            may_control(&p, Some(&caller(&[GUEST, 12]))),
            Err(Denial::NotInGroups {
                allowed: vec![6, 9]
            })
        );
        assert_eq!(may_control(&p, None), Err(Denial::UnknownCaller));
    }

    #[test]
    fn an_empty_allow_list_turns_chat_control_off_with_a_reason() {
        let denial = may_control(&groups(&[]), Some(&caller(&[6]))).unwrap_err();
        assert_eq!(denial, Denial::ChatControlOff);
        assert!(denial.reply("play").contains("turned off"));
        assert!(denial.reply("play").contains("panel"));
    }

    #[test]
    fn denial_replies_say_why() {
        let r = Denial::NotInGroups {
            allowed: vec![6, 9],
        }
        .reply("skip");
        assert!(r.starts_with("Refused !skip:"), "{r}");
        assert!(r.contains("#6, #9"), "{r}");
        assert!(Denial::GuestOnly.reply("vol").contains("guests"));
    }

    /// Review finding on #112: two saved bots in one channel, both with
    /// chat control off, answered each other's `!stop refused: …` forever,
    /// because the reply parsed as `!stop`. No refusal may parse as a
    /// command, for any verb or reason.
    #[test]
    fn no_denial_reply_parses_as_a_command() {
        let denials = [
            Denial::ChatControlOff,
            Denial::GuestOnly,
            Denial::NotInGroups { allowed: vec![6] },
            Denial::NotInGroups {
                allowed: vec![6, 9],
            },
            Denial::UnknownCaller,
            Denial::NoBotAllows,
        ];
        let verbs = [
            "play", "radio", "stop", "pause", "resume", "skip", "next", "prev", "vol", "help",
            "np", "queue",
        ];
        for denial in &denials {
            for verb in verbs {
                let reply = denial.reply(verb);
                assert!(
                    matches!(
                        crate::chat::parse(&reply),
                        Err(crate::chat::ParseError::Unknown)
                    ),
                    "{reply:?} parses as {:?}",
                    crate::chat::parse(&reply)
                );
            }
        }
    }

    #[test]
    fn the_summon_gate_is_the_union_of_the_servers_bots() {
        let mixed = [groups(&[6]), groups(&[9])];
        assert_eq!(may_control_any(&mixed, Some(&caller(&[9]))), Ok(()));
        assert_eq!(
            may_control_any(&mixed, Some(&caller(&[GUEST]))),
            Err(Denial::NoBotAllows)
        );
        // All bots agree: their own reply, naming the groups.
        let same = [groups(&[6]), groups(&[6])];
        assert_eq!(
            may_control_any(&same, Some(&caller(&[GUEST]))),
            Err(Denial::NotInGroups { allowed: vec![6] })
        );
        // One open bot opens summon on its server.
        let open = [groups(&[6]), ChatCommandPolicy::Everyone];
        assert_eq!(may_control_any(&open, None), Ok(()));
        // No saved bot: the default applies.
        assert_eq!(
            may_control_any(&[], Some(&caller(&[GUEST]))),
            may_control(&DEFAULT_CHAT_COMMAND_POLICY, Some(&caller(&[GUEST])))
        );
    }
}
