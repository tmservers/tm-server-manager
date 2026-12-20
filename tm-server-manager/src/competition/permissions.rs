use std::ops::{BitAnd, BitOr, Not};

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub(crate) struct CompetitionPermissionsV1(pub(super) u64);

impl CompetitionPermissionsV1 {
    pub const NONE: CompetitionPermissionsV1 = CompetitionPermissionsV1(0);

    /// This is a special Permission which implicitly acts as a "Role".
    pub const OWNER: CompetitionPermissionsV1 = CompetitionPermissionsV1(1);

    pub const COMPETITION_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 4);
    pub const COMPETITION_EDIT_NAME: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 5);
    pub const COMPETITION_DELETE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 6);

    pub const CONNECTION_CONNECT: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 7);
    pub const CONNECTION_CONFIGURE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 8);
    pub const CONNECTION_CONFIGURED: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 9);
    pub const CONNECTION_DELETE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 10);

    pub const NODE_MOVE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 11);
    pub const NODE_DELETE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 12);
    pub const NODE_NAME_EDIT: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 13);

    pub const PERMISSION_MEMBER_ADD: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 14);
    pub const PERMISSION_MEMBER_EDIT_PERMISSION: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 15);
    pub const PERMISSION_MEMBER_REMOVE: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 16);
    pub const PERMISSION_ROLE_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 17);
    pub const PERMISSION_ROLE_EDIT_PERMISSION: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 18);
    pub const PERMISSION_ROLE_MEMBER_ASSIGN: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 19);
    pub const PERMISSION_ROLE_MEMBER_REMOVE: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 20);
    pub const PERMISSION_ROLE_REMOVE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 21);

    pub const RAW_SERVER_ADD: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 22);
    pub const RAW_SERVER_REMOVE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 23);

    pub const LEADERBOARD_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 24);
    pub const LEADERBOARD_DELETE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 25);
    pub const LEADERBOARD_CONFIGURE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 26);
    pub const LEADERBOARD_CONFIGURED: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 27);

    pub const REGISTRATION_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 28);
    pub const REGISTRATION_CONFIGURE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 29);
    pub const REGISTRATION_CONFIGURED: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 30);
    pub const REGISTRATION_OPEN: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 31);
    pub const REGISTRATION_CLOSE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 32);

    pub const MATCH_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 33);
    pub const MATCH_DELETE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 34);
    pub const MATCH_CONFIGURE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 35);
    pub const MATCH_CONFIGURED: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 36);
    pub const MATCH_START: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 37);
    pub const MATCH_SEND_CHAT: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 38);
    pub const MATCH_ASSIGN_SERVER: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 39);

    pub const SCHEDULE_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 40);

    pub const INPUT_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 41);
    pub const OUTPUT_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 42);

    pub const SERVER_CREATE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 43);

    pub const TRACKMANIA_SPECTATE_MATCHES: CompetitionPermissionsV1 =
        CompetitionPermissionsV1(1 << 44);

    pub const SHARED_CONFIG: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 45);

    pub const MATCH_RESEED: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 46);

    /// Changing the scripts of leaderboard steps, on top of the permission to change the steps.
    pub const SCRIPT_EDIT: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 47);

    /// Writing the manialinks of the competition, which run on the machines of the players.
    pub const MANIALINK_EDIT: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 48);

    /// Writing values the manialinks of the matches show.
    pub const MATCH_UI_WRITE: CompetitionPermissionsV1 = CompetitionPermissionsV1(1 << 49);

    pub const NADEO_ACCOUNT_MANAGE: Self = Self(1 << 50);
    pub const MONITORING_CREATE: Self = Self(1 << 51);
    pub const MONITORING_CONFIGURE: Self = Self(1 << 52);
    pub const MONITORING_RUN: Self = Self(1 << 53);
    pub const LEADERBOARD_FINISH: Self = Self(1 << 54);

    pub(crate) fn has(self, perm: Self) -> bool {
        self.bypass() || (perm & !self) == CompetitionPermissionsV1::NONE
    }

    fn bypass(self) -> bool {
        // Owner bypass
        if get_bit_at(self.0, 0) {
            return true;
        }

        false
    }
}

impl BitAnd for CompetitionPermissionsV1 {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        CompetitionPermissionsV1(self.0 & rhs.0)
    }
}

impl Not for CompetitionPermissionsV1 {
    type Output = Self;

    fn not(self) -> Self::Output {
        CompetitionPermissionsV1(!self.0)
    }
}

impl BitOr for CompetitionPermissionsV1 {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        CompetitionPermissionsV1(self.0 | rhs.0)
    }
}

fn get_bit_at(input: u64, n: u8) -> bool {
    if n < 64 { input & (1 << n) != 0 } else { false }
}
