//! Who may change a camera through the control socket: the accounts the config names
//! (`control_users`), and the one account a camera is claimed for.
//!
//! The kernel says which account connected (`SO_PEERCRED`), so a request needs no password and
//! cannot name another account. Everyone who may connect may read (`list`, `controls`, `modes`,
//! `frame`).
//!
//! - **Changes** (`set`, `setd`, `mode`, `isp`, `start`): the accounts in `control_users`, and
//!   root. With no `control_users`, everyone who may connect. While a camera is claimed, only the
//!   account it is claimed for, root included in the refused.
//! - **Off and the preview** (`stop`, `set_preview`, `set <preview control>`): the same accounts,
//!   claimed or not, and the account it is claimed for. A camera can always be turned off, and the
//!   preview is the viewer's own picture.
//! - **Claims** (`claim`, `unclaim`): root only. A claim ends with the connection that made it, with
//!   `unclaim`, or when another claim takes its place.
//!
//! `unclaim` gives the camera back: what was set on it at run time (the mode, the controls, the 3A
//! loop's, the processed outputs with the rotation, the colour) goes, whoever set it, and the
//! camera is as the config starts it. It opens again for that, once, and only if something was set.
//! A device that keeps its own values (a V4L2 node) gets those from before the first set. Left
//! alone: the preview, and a camera that is off. A claim that ends with its connection changes
//! nothing: whoever made it may be about to claim the camera again. An `unclaim` after it still
//! gives the camera back, and so does a claim for another account.

use crate::config::{Config, ConfigError, UserSpec};

/// The account a process outside this user namespace shows up as: it is nobody in particular, so it
/// is never one who may change a camera.
pub const NOBODY: u32 = 65_534;

/// The account behind a control connection, and which connection it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caller {
    pub uid: u32,
    pub connection: u64,
}

/// A camera claimed for one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Claim {
    pub uid: u32,
    pub name: String,
    /// The connection the claim lasts as long as.
    pub connection: u64,
}

/// What a request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// The camera.
    Camera,
    /// Off, or the preview.
    OffOrPreview,
}

impl Change {
    /// What a request changes and the camera it names, if it changes one.
    pub(crate) fn of<'a>(verb: &str, args: &[&'a str]) -> Option<(Self, &'a str)> {
        let change = match (verb, args) {
            ("set", [_, control, ..]) if crate::control::PREVIEW_CONTROLS.contains(control) => {
                Self::OffOrPreview
            }
            ("stop" | "set_preview", _) => Self::OffOrPreview,
            ("set" | "setd" | "mode" | "isp" | "start", _) => Self::Camera,
            _ => return None,
        };
        args.first().map(|id| (change, *id))
    }
}

/// Whether `uid` may make `change` to a camera, or why not.
pub(crate) fn may(
    users: Option<&[u32]>,
    claim: Option<&Claim>,
    uid: u32,
    change: Change,
) -> Result<(), String> {
    match claim {
        Some(claim) if claim.uid == uid => return Ok(()),
        Some(claim) if change == Change::Camera => {
            return Err(format!("claimed by {}", claim.name));
        }
        _ => {}
    }
    match users {
        Some(users) if uid != 0 && !users.contains(&uid) => {
            Err(format!("uid {uid} may not change cameras (control_users)"))
        }
        _ => Ok(()),
    }
}

/// The claim a `claim <id> <uid> <name>` request from `caller` asks for.
pub(crate) fn asked(caller: Caller, uid: &str, name: &str) -> Result<Claim, String> {
    root(caller)?;
    let uid: u32 = uid
        .parse()
        .map_err(|_| "the claim's account must be a uid".to_string())?;
    if uid == NOBODY || uid == u32::MAX {
        return Err(format!("uid {uid} is no account of its own"));
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if name.is_empty() || name.len() > 64 || name == "-" || !name.bytes().all(plain) {
        return Err("the claim's name must be letters, digits, '.', '_' or '-'".to_string());
    }
    Ok(Claim {
        uid,
        name: name.to_string(),
        connection: caller.connection,
    })
}

/// `Err` unless the caller is root.
pub(crate) fn root(caller: Caller) -> Result<(), String> {
    if caller.uid == 0 {
        Ok(())
    } else {
        Err("only root claims cameras".to_string())
    }
}

/// The accounts in the config's `control_users` (`/etc/passwd` is read for names).
pub(crate) fn resolve(config: &Config) -> Result<Option<Vec<u32>>, ConfigError> {
    let Some(users) = &config.control_users else {
        return Ok(None);
    };
    let refused = |message| ConfigError::Socket {
        key: "control_users",
        message,
    };
    let mut accounts = None;
    let mut uids = Vec::with_capacity(users.len());
    for user in users {
        let uid = match user {
            UserSpec::Uid(uid) => *uid,
            UserSpec::Name(name) => {
                if accounts.is_none() {
                    // The same `name:x:id:..` lines as /etc/group's.
                    let text = std::fs::read_to_string("/etc/passwd")
                        .map_err(|e| refused(format!("user {name:?} cannot be looked up: {e}")))?;
                    accounts = Some(crate::access::parse_groups(&text));
                }
                let found = accounts.iter().flatten().find(|(known, _)| known == name);
                found
                    .map(|(_, uid)| *uid)
                    .ok_or_else(|| refused(format!("user {name:?} is not in /etc/passwd")))?
            }
        };
        if uid == NOBODY {
            return Err(refused(format!("uid {NOBODY} is no account of its own")));
        }
        uids.push(uid);
    }
    Ok(Some(uids))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELIOS: u32 = 900;
    const ADDON: u32 = 962;
    const OTHER: u32 = 963;

    #[test]
    fn who_may_change_a_camera_and_who_may_turn_it_off() {
        let claim = Claim {
            uid: ADDON,
            name: "photonvision".into(),
            connection: 1,
        };
        let users = Some(&[HELIOS][..]);
        // (control_users, claimed, account): may change it, may turn it off.
        for (users, claimed, uid, camera, off) in [
            (None, false, OTHER, true, true),
            (None, true, OTHER, false, true),
            (None, true, ADDON, true, true),
            (users, false, HELIOS, true, true),
            (users, false, 0, true, true),
            (users, false, ADDON, false, false),
            (users, true, HELIOS, false, true),
            (users, true, 0, false, true),
            (users, true, ADDON, true, true),
            (users, true, OTHER, false, false),
        ] {
            let claim = claimed.then_some(&claim);
            for (change, want) in [(Change::Camera, camera), (Change::OffOrPreview, off)] {
                let got = may(users, claim, uid, change);
                assert_eq!(
                    got.is_ok(),
                    want,
                    "{users:?} {claim:?} {uid} {change:?}: {got:?}"
                );
            }
        }
        assert_eq!(
            may(users, Some(&claim), HELIOS, Change::Camera),
            Err("claimed by photonvision".to_string())
        );
    }

    #[test]
    fn every_request_that_changes_a_camera_is_checked() {
        let camera = Some((Change::Camera, "cam0"));
        let other = Some((Change::OffOrPreview, "cam0"));
        for (line, want) in [
            ("set cam0 exposure 100 0", camera),
            ("set cam0 rotation 90 0", camera),
            ("set cam0 preview_quality 50 0", other),
            ("setd cam0 0x1 2", camera),
            ("mode cam0 640x480", camera),
            ("isp cam0 size=raw", camera),
            ("start cam0", camera),
            ("stop cam0", other),
            ("set_preview cam0 quality=50", other),
            ("list", None),
            ("controls cam0", None),
            ("getd cam0 0x1", None),
            ("modes cam0", None),
            ("frame cam0", None),
        ] {
            let words: Vec<&str> = line.split(' ').collect();
            assert_eq!(Change::of(words[0], &words[1..]), want, "{line}");
        }
    }

    #[test]
    fn a_claim_is_roots_and_names_one_real_account() {
        let caller = |uid| Caller { uid, connection: 7 };
        assert!(asked(caller(0), "962", "photonvision").is_ok());
        for (uid, account, name) in [
            (HELIOS, "962", "x"),
            (0, "65534", "x"),
            (0, "4294967295", "x"),
            (0, "nobody", "x"),
            (0, "962", "two=words"),
            (0, "962", "-"),
        ] {
            assert!(
                asked(caller(uid), account, name).is_err(),
                "{uid} {account} {name}"
            );
        }
        let users = |list: &str| {
            let text = format!("socket_dir = \"/tmp\"\ncontrol_users = {list}\n");
            resolve(&Config::parse(&text).expect("config"))
        };
        assert_eq!(users("[\"root\", 901]").expect("users"), Some(vec![0, 901]));
        assert_eq!(users("[]").expect("no one but root"), Some(vec![]));
        assert!(users("[65534]").is_err());
        assert!(users("[\"styx-no-such-user\"]").is_err());
    }
}
