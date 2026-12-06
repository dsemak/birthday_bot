//! Authorization policy.
//!
//! [`authorize`] is a pure function, so the whole permission matrix is table-tested.
//! It fails closed: a failed or missing role lookup never allows an action, and
//! maintainer functions work only in the maintainer's private chat.

pub mod actor;
pub mod cache;

use teloxide::types::{ChatId, UserId};

use crate::config::Maintainers;

/// Type of the chat an update came from (mirrors `storage::chats::ChatKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatKind {
    /// Private chat with a user.
    Private,
    /// Basic group.
    Group,
    /// Supergroup.
    Supergroup,
    /// Channel (not supported).
    Channel,
}

/// Who performed the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Actor {
    /// A real Telegram user. For a callback this is always `query.from`.
    User(UserId),
    /// A group admin writing anonymously (`sender_chat` is the chat itself).
    AnonymousAdmin,
    /// A message sent on behalf of another chat, such as a linked channel.
    ForeignChannel,
    /// No usable sender (no `from`, a bot or a service account).
    Unknown,
}

/// What the actor wants to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// "Upcoming" and help, allowed to every member. Anything that discloses all the
    /// chat's data uses [`Action::Export`] instead.
    Read,
    /// Creating, editing or deleting records.
    Mutate,
    /// Chat settings, including enabling and disabling notifications.
    Settings,
    /// Importing a file.
    Import,
    /// Viewing the full list or cards and exporting a file.
    Export,
    /// Deleting all data of the chat (`/forget`).
    Forget,
    /// Maintainer functions (`/status`, `/backup`).
    Maintainer,
}

/// Role of a user in a group, from `getChatMember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Creator of the chat.
    Owner,
    /// Administrator.
    Admin,
    /// Ordinary member.
    Member,
    /// Restricted member (still in the chat).
    Restricted,
    /// Not in the chat: left, kicked or banned.
    Left,
}

impl Role {
    /// `true` for creator and administrator, the roles that may manage the chat.
    pub const fn is_privileged(self) -> bool {
        match self {
            Self::Owner | Self::Admin => true,
            Self::Member | Self::Restricted | Self::Left => false,
        }
    }
}

/// Result of looking up the role of the actor (input of [`authorize`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoleLookup {
    /// Not looked up because [`requires_role`] said it is not needed.
    NotRequested,
    /// The role reported by `getChatMember` (possibly cached).
    Known(Role),
    /// `getChatMember` failed; the result must not be cached.
    Failed,
}

/// Why an action was denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DenyReason {
    /// The chat is a channel, which is not supported. Silent.
    Channel,
    /// The update has no usable sender. Silent.
    UnknownActor,
    /// The message was sent on behalf of another channel. Silent.
    ForeignChannel,
    /// The actor cannot appear in this chat type. Silent.
    UnsupportedActor,
    /// A user acting in a private chat that is not their own. Silent.
    NotChatOwner,
    /// A maintainer function outside the maintainer's private chat. Silent, so the
    /// command looks unknown.
    NotMaintainer,
    /// The user is not a member of the group. Short refusal.
    NotMember,
    /// A member asked for an admin-only action. Short refusal.
    NotAdmin,
    /// The role was needed but not looked up (a caller bug). Silent.
    RoleNotChecked,
}

impl DenyReason {
    /// `true` if the user gets a short refusal; `false` if the update is silently ignored.
    pub const fn notifies_user(self) -> bool {
        match self {
            Self::NotMember | Self::NotAdmin => true,
            Self::Channel
            | Self::UnknownActor
            | Self::ForeignChannel
            | Self::UnsupportedActor
            | Self::NotChatOwner
            | Self::NotMaintainer
            | Self::RoleNotChecked => false,
        }
    }

    /// Stable code for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::UnknownActor => "unknown_actor",
            Self::ForeignChannel => "foreign_channel",
            Self::UnsupportedActor => "unsupported_actor",
            Self::NotChatOwner => "not_chat_owner",
            Self::NotMaintainer => "not_maintainer",
            Self::NotMember => "not_member",
            Self::NotAdmin => "not_admin",
            Self::RoleNotChecked => "role_not_checked",
        }
    }
}

/// Outcome of the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Decision {
    /// The action may proceed.
    Allow,
    /// The action is denied.
    Deny(DenyReason),
    /// Rights could not be checked (API error); nothing is executed.
    RetryLater,
}

impl Decision {
    /// `true` only for [`Decision::Allow`].
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Everything the policy needs to know about an update except the role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuthRequest {
    /// Chat the update belongs to.
    pub chat_id: ChatId,
    /// Type of that chat.
    pub kind: ChatKind,
    /// Who acts.
    pub actor: Actor,
    /// What is requested.
    pub action: Action,
    /// Result of [`is_maintainer`] for the actor.
    pub is_maintainer: bool,
}

/// Returns `true` when `actor` is a maintainer; the bot's only maintainer check.
pub fn is_maintainer(maintainers: &Maintainers, actor: &Actor) -> bool {
    match actor {
        Actor::User(id) => maintainers.contains(id.0),
        Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => false,
    }
}

/// Returns `true` when [`authorize`] needs the actor's role from `getChatMember`.
///
/// Kept separate so role lookups stay lazy.
pub const fn requires_role(request: &AuthRequest) -> bool {
    match request.kind {
        ChatKind::Group | ChatKind::Supergroup => match request.actor {
            Actor::User(_) => match request.action {
                Action::Maintainer => false,
                Action::Read
                | Action::Mutate
                | Action::Settings
                | Action::Import
                | Action::Export
                | Action::Forget => true,
            },
            Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => false,
        },
        ChatKind::Private | ChatKind::Channel => false,
    }
}

/// The permission matrix: decides whether `request` may proceed.
///
/// `role` matters only when [`requires_role`] is `true`; if it is needed but
/// [`RoleLookup::NotRequested`], the action is denied.
pub const fn authorize(request: &AuthRequest, role: RoleLookup) -> Decision {
    let deny = Decision::Deny;
    match request.actor {
        Actor::Unknown => return deny(DenyReason::UnknownActor),
        Actor::ForeignChannel => return deny(DenyReason::ForeignChannel),
        Actor::User(_) | Actor::AnonymousAdmin => {}
    }
    match request.kind {
        ChatKind::Channel => deny(DenyReason::Channel),
        ChatKind::Private => authorize_private(request),
        ChatKind::Group | ChatKind::Supergroup => authorize_group(request, role),
    }
}

/// Private chat: the owner may do everything; maintainer functions need the flag too.
const fn authorize_private(request: &AuthRequest) -> Decision {
    let user = match request.actor {
        Actor::User(user) => user,
        Actor::AnonymousAdmin => return Decision::Deny(DenyReason::UnsupportedActor),
        Actor::ForeignChannel => return Decision::Deny(DenyReason::ForeignChannel),
        Actor::Unknown => return Decision::Deny(DenyReason::UnknownActor),
    };
    let is_owner = user_owns_private_chat(user, request.chat_id);
    match request.action {
        Action::Maintainer => {
            if is_owner && request.is_maintainer {
                Decision::Allow
            } else {
                Decision::Deny(DenyReason::NotMaintainer)
            }
        }
        Action::Read
        | Action::Mutate
        | Action::Settings
        | Action::Import
        | Action::Export
        | Action::Forget => {
            if is_owner {
                Decision::Allow
            } else {
                Decision::Deny(DenyReason::NotChatOwner)
            }
        }
    }
}

/// Group or supergroup: no maintainer functions; the anonymous admin is an admin.
const fn authorize_group(request: &AuthRequest, role: RoleLookup) -> Decision {
    if let Action::Maintainer = request.action {
        return Decision::Deny(DenyReason::NotMaintainer);
    }
    match request.actor {
        Actor::AnonymousAdmin => return Decision::Allow,
        Actor::ForeignChannel => return Decision::Deny(DenyReason::ForeignChannel),
        Actor::Unknown => return Decision::Deny(DenyReason::UnknownActor),
        Actor::User(_) => {}
    }
    let role = match role {
        RoleLookup::Known(role) => role,
        RoleLookup::Failed => return Decision::RetryLater,
        RoleLookup::NotRequested => return Decision::Deny(DenyReason::RoleNotChecked),
    };
    match request.action {
        Action::Read => match role {
            Role::Owner | Role::Admin | Role::Member | Role::Restricted => Decision::Allow,
            Role::Left => Decision::Deny(DenyReason::NotMember),
        },
        Action::Mutate
        | Action::Settings
        | Action::Import
        | Action::Export
        | Action::Forget
        | Action::Maintainer => match role {
            Role::Owner | Role::Admin => Decision::Allow,
            Role::Member | Role::Restricted => Decision::Deny(DenyReason::NotAdmin),
            Role::Left => Decision::Deny(DenyReason::NotMember),
        },
    }
}

/// A private chat id equals its user's id; group ids are negative and never match.
const fn user_owns_private_chat(user: UserId, chat: ChatId) -> bool {
    chat.0 > 0 && chat.0 as u64 == user.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: ChatId = ChatId(4242);
    const GROUP: ChatId = ChatId(-100_500);
    const USER: UserId = UserId(4242);
    const STRANGER: UserId = UserId(777);

    /// Every action, in declaration order.
    pub const ALL_ACTIONS: [Action; 7] = [
        Action::Read,
        Action::Mutate,
        Action::Settings,
        Action::Import,
        Action::Export,
        Action::Forget,
        Action::Maintainer,
    ];

    fn request(chat_id: ChatId, kind: ChatKind, actor: Actor, action: Action) -> AuthRequest {
        AuthRequest {
            chat_id,
            kind,
            actor,
            action,
            is_maintainer: false,
        }
    }

    fn maintainer(mut request: AuthRequest) -> AuthRequest {
        request.is_maintainer = true;
        request
    }

    /// `true` for actions that need creator/administrator in a group.
    fn admin_only(action: Action) -> bool {
        match action {
            Action::Read => false,
            Action::Mutate
            | Action::Settings
            | Action::Import
            | Action::Export
            | Action::Forget
            | Action::Maintainer => true,
        }
    }

    // --- Full permission matrix -------------------------------------------

    /// Group subject of the permission matrix.
    #[derive(Debug, Clone, Copy)]
    enum Subject {
        Role(Role),
        Anonymous,
        ForeignChannel,
        Unknown,
    }

    /// Lookup outcome of the permission matrix.
    #[derive(Debug, Clone, Copy)]
    enum Api {
        Ok,
        Error,
    }

    /// Expected decision in a group, written independently of the implementation.
    /// The maintainer flag is not a parameter: it gives no rights in groups.
    fn expected_group(subject: Subject, api: Api, action: Action) -> Decision {
        use Decision::{Allow, Deny, RetryLater};
        if let Action::Maintainer = action {
            return match subject {
                Subject::ForeignChannel => Deny(DenyReason::ForeignChannel),
                Subject::Unknown => Deny(DenyReason::UnknownActor),
                _ => Deny(DenyReason::NotMaintainer),
            };
        }
        match (subject, api) {
            (Subject::Anonymous, _) => Allow,
            (Subject::ForeignChannel, _) => Deny(DenyReason::ForeignChannel),
            (Subject::Unknown, _) => Deny(DenyReason::UnknownActor),
            (Subject::Role(_), Api::Error) => RetryLater,
            (Subject::Role(Role::Owner | Role::Admin), Api::Ok) => Allow,
            (Subject::Role(Role::Member | Role::Restricted), Api::Ok) => {
                if admin_only(action) {
                    Deny(DenyReason::NotAdmin)
                } else {
                    Allow
                }
            }
            (Subject::Role(Role::Left), Api::Ok) => Deny(DenyReason::NotMember),
        }
    }

    #[test]
    fn full_matrix_group_and_supergroup() {
        let subjects = [
            Subject::Role(Role::Owner),
            Subject::Role(Role::Admin),
            Subject::Role(Role::Member),
            Subject::Role(Role::Restricted),
            Subject::Role(Role::Left),
            Subject::Anonymous,
            Subject::ForeignChannel,
            Subject::Unknown,
        ];
        let mut cells = 0;
        for kind in [ChatKind::Group, ChatKind::Supergroup] {
            for subject in subjects {
                for api in [Api::Ok, Api::Error] {
                    for action in ALL_ACTIONS {
                        for is_maint in [false, true] {
                            let (actor, role) = match (subject, api) {
                                (Subject::Role(role), Api::Ok) => {
                                    (Actor::User(USER), RoleLookup::Known(role))
                                }
                                (Subject::Role(_), Api::Error) => {
                                    (Actor::User(USER), RoleLookup::Failed)
                                }
                                (Subject::Anonymous, _) => {
                                    (Actor::AnonymousAdmin, RoleLookup::NotRequested)
                                }
                                (Subject::ForeignChannel, _) => {
                                    (Actor::ForeignChannel, RoleLookup::NotRequested)
                                }
                                (Subject::Unknown, _) => (Actor::Unknown, RoleLookup::NotRequested),
                            };
                            let mut req = request(GROUP, kind, actor, action);
                            req.is_maintainer = is_maint;
                            assert_eq!(
                                authorize(&req, role),
                                expected_group(subject, api, action),
                                "{kind:?} {subject:?} {api:?} {action:?} maintainer={is_maint}"
                            );
                            cells += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(cells, 2 * 8 * 2 * 7 * 2);
    }

    #[test]
    fn full_matrix_private() {
        for action in ALL_ACTIONS {
            for is_maint in [false, true] {
                for role in [
                    RoleLookup::NotRequested,
                    RoleLookup::Failed,
                    RoleLookup::Known(Role::Left),
                ] {
                    // Owner of the private chat: the role is irrelevant.
                    let mut req = request(PRIVATE, ChatKind::Private, Actor::User(USER), action);
                    req.is_maintainer = is_maint;
                    let expected = match action {
                        Action::Maintainer if is_maint => Decision::Allow,
                        Action::Maintainer => Decision::Deny(DenyReason::NotMaintainer),
                        _ => Decision::Allow,
                    };
                    assert_eq!(authorize(&req, role), expected, "{action:?} {is_maint}");

                    // A different user in someone else's private chat.
                    req.actor = Actor::User(STRANGER);
                    let expected = match action {
                        Action::Maintainer => Decision::Deny(DenyReason::NotMaintainer),
                        _ => Decision::Deny(DenyReason::NotChatOwner),
                    };
                    assert_eq!(authorize(&req, role), expected, "{action:?} stranger");

                    for (actor, reason) in [
                        (Actor::AnonymousAdmin, DenyReason::UnsupportedActor),
                        (Actor::ForeignChannel, DenyReason::ForeignChannel),
                        (Actor::Unknown, DenyReason::UnknownActor),
                    ] {
                        req.actor = actor;
                        assert_eq!(
                            authorize(&req, role),
                            Decision::Deny(reason),
                            "{action:?} {actor:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn full_matrix_channel_denies_everything() {
        for action in ALL_ACTIONS {
            for is_maint in [false, true] {
                for actor in [Actor::User(USER), Actor::AnonymousAdmin] {
                    for role in [
                        RoleLookup::NotRequested,
                        RoleLookup::Failed,
                        RoleLookup::Known(Role::Owner),
                    ] {
                        let mut req = request(GROUP, ChatKind::Channel, actor, action);
                        req.is_maintainer = is_maint;
                        assert_eq!(authorize(&req, role), Decision::Deny(DenyReason::Channel));
                        assert!(!requires_role(&req));
                    }
                }
            }
        }
    }

    // --- Members cannot change chat data ---------------------------------

    #[test]
    fn member_cannot_remove_disable_or_import() {
        for kind in [ChatKind::Group, ChatKind::Supergroup] {
            for action in [
                Action::Mutate,
                Action::Settings,
                Action::Import,
                Action::Forget,
            ] {
                let req = request(GROUP, kind, Actor::User(USER), action);
                assert_eq!(
                    authorize(&req, RoleLookup::Known(Role::Member)),
                    Decision::Deny(DenyReason::NotAdmin)
                );
            }
        }
    }

    #[test]
    fn member_may_read_upcoming_but_not_full_list() {
        let read = request(GROUP, ChatKind::Group, Actor::User(USER), Action::Read);
        assert!(authorize(&read, RoleLookup::Known(Role::Member)).is_allowed());
        let list = request(GROUP, ChatKind::Group, Actor::User(USER), Action::Export);
        assert_eq!(
            authorize(&list, RoleLookup::Known(Role::Member)),
            Decision::Deny(DenyReason::NotAdmin)
        );
    }

    // --- sender_chat -----------------------------------------------------

    #[test]
    fn anonymous_admin_is_admin_without_role_lookup() {
        for action in ALL_ACTIONS {
            let req = request(GROUP, ChatKind::Supergroup, Actor::AnonymousAdmin, action);
            assert!(!requires_role(&req));
            let expected = match action {
                Action::Maintainer => Decision::Deny(DenyReason::NotMaintainer),
                _ => Decision::Allow,
            };
            assert_eq!(authorize(&req, RoleLookup::NotRequested), expected);
        }
    }

    #[test]
    fn foreign_channel_gets_nothing_even_with_admin_role() {
        for action in ALL_ACTIONS {
            let req = request(GROUP, ChatKind::Group, Actor::ForeignChannel, action);
            assert!(!requires_role(&req));
            let decision = authorize(&req, RoleLookup::Known(Role::Owner));
            assert_eq!(decision, Decision::Deny(DenyReason::ForeignChannel));
            assert!(!DenyReason::ForeignChannel.notifies_user());
        }
    }

    // --- Maintainer ------------------------------------------------------

    #[test]
    fn maintainer_has_no_implicit_rights_in_groups() {
        for action in [
            Action::Mutate,
            Action::Settings,
            Action::Import,
            Action::Export,
            Action::Forget,
        ] {
            let req = maintainer(request(GROUP, ChatKind::Group, Actor::User(USER), action));
            assert_eq!(
                authorize(&req, RoleLookup::Known(Role::Member)),
                Decision::Deny(DenyReason::NotAdmin)
            );
            assert_eq!(
                authorize(&req, RoleLookup::Known(Role::Left)),
                Decision::Deny(DenyReason::NotMember)
            );
        }
    }

    #[test]
    fn maintainer_functions_only_in_own_private_chat() {
        let own = maintainer(request(
            PRIVATE,
            ChatKind::Private,
            Actor::User(USER),
            Action::Maintainer,
        ));
        assert!(authorize(&own, RoleLookup::NotRequested).is_allowed());

        let group = maintainer(request(
            GROUP,
            ChatKind::Group,
            Actor::User(USER),
            Action::Maintainer,
        ));
        assert!(!requires_role(&group));
        let decision = authorize(&group, RoleLookup::Known(Role::Owner));
        assert_eq!(decision, Decision::Deny(DenyReason::NotMaintainer));
        assert!(!DenyReason::NotMaintainer.notifies_user());

        let not_maint = request(
            PRIVATE,
            ChatKind::Private,
            Actor::User(USER),
            Action::Maintainer,
        );
        assert_eq!(
            authorize(&not_maint, RoleLookup::NotRequested),
            Decision::Deny(DenyReason::NotMaintainer)
        );
    }

    #[test]
    fn is_maintainer_reads_config_for_users_only() {
        let maintainers: Maintainers = serde_json::from_str("[4242]").unwrap();
        assert!(is_maintainer(&maintainers, &Actor::User(USER)));
        assert!(!is_maintainer(&maintainers, &Actor::User(STRANGER)));
        for actor in [Actor::AnonymousAdmin, Actor::ForeignChannel, Actor::Unknown] {
            assert!(!is_maintainer(&maintainers, &actor));
        }
        let none: Maintainers = serde_json::from_str("[]").unwrap();
        assert!(!is_maintainer(&none, &Actor::User(USER)));
    }

    // --- Fail-closed and lazy lookups -------------------------------------

    #[test]
    fn api_error_gives_retry_later_never_allow() {
        for action in ALL_ACTIONS {
            let req = request(GROUP, ChatKind::Group, Actor::User(USER), action);
            let decision = authorize(&req, RoleLookup::Failed);
            assert!(!decision.is_allowed());
            if !matches!(action, Action::Maintainer) {
                assert_eq!(decision, Decision::RetryLater);
            }
        }
    }

    #[test]
    fn missing_lookup_fails_closed() {
        for action in ALL_ACTIONS {
            let req = request(GROUP, ChatKind::Group, Actor::User(USER), action);
            assert!(!authorize(&req, RoleLookup::NotRequested).is_allowed());
        }
    }

    #[test]
    fn role_is_required_only_for_users_in_groups() {
        for action in ALL_ACTIONS {
            let group_user = request(GROUP, ChatKind::Group, Actor::User(USER), action);
            assert_eq!(
                requires_role(&group_user),
                !matches!(action, Action::Maintainer)
            );
            let private = request(PRIVATE, ChatKind::Private, Actor::User(USER), action);
            assert!(!requires_role(&private));
            for actor in [Actor::AnonymousAdmin, Actor::ForeignChannel, Actor::Unknown] {
                let req = request(GROUP, ChatKind::Supergroup, actor, action);
                assert!(!requires_role(&req));
            }
        }
    }

    #[test]
    fn private_chat_owner_requires_matching_positive_id() {
        assert!(user_owns_private_chat(USER, PRIVATE));
        assert!(!user_owns_private_chat(USER, ChatId(-4242)));
        assert!(!user_owns_private_chat(STRANGER, PRIVATE));
    }

    #[test]
    fn deny_reasons_classify_refusals() {
        assert!(DenyReason::NotAdmin.notifies_user());
        assert!(DenyReason::NotMember.notifies_user());
        for reason in [
            DenyReason::Channel,
            DenyReason::UnknownActor,
            DenyReason::ForeignChannel,
            DenyReason::UnsupportedActor,
            DenyReason::NotChatOwner,
            DenyReason::NotMaintainer,
            DenyReason::RoleNotChecked,
        ] {
            assert!(!reason.notifies_user(), "{reason:?}");
            assert!(!reason.as_str().is_empty());
        }
        assert!(Role::Owner.is_privileged() && Role::Admin.is_privileged());
        assert!(!Role::Member.is_privileged() && !Role::Restricted.is_privileged());
        assert!(!Role::Left.is_privileged());
    }
}
