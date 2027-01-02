//! The provider seam.
//!
//! A provider creates, tags, inspects and destroys machines. Everything below
//! is deliberately free of hypervisor vocabulary -- no numeric identifiers, no
//! identifier ranges, no resource pools, no task handles, no API tokens. Those
//! are a provider's business, and a lint guard fails the build if they appear
//! outside one.
//!
//! The contract is written out in `docs/providers.md`; this is its executable
//! half.

use std::fmt;
use std::net::IpAddr;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// A machine, as the provider that made it refers to it.
///
/// Opaque on purpose. The core stores it, hands it back, and never parses it:
/// the moment anything outside a provider tries to read structure out of this
/// string, the seam has stopped meaning anything.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MachineRef(String);

impl MachineRef {
    pub fn new(s: impl Into<String>) -> Self {
        MachineRef(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MachineRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What to make.
#[derive(Debug, Clone)]
pub struct CreateRequest {
    /// A human-facing name for the machine. Providers may have to mangle it.
    pub name: String,
    /// Which template to make it from. Opaque to the core: this came out of
    /// the site registry and means whatever the provider says it means.
    pub template: String,
    pub cores: Option<u16>,
    pub ram_gb: Option<u16>,
    /// A blank disk to attach, in gibibytes, for the session's storage pool.
    ///
    /// Attached rather than carried by the template on purpose. Where cloning
    /// is a byte-for-byte copy, a data disk in the template is copied in full
    /// on every session whether or not anything is on it -- so this is created,
    /// not copied, and its size is a per-session decision rather than one
    /// frozen when the template was built.
    ///
    /// `None` means the template already provides one.
    pub data_disk_gb: Option<u32>,
    /// When this machine stops being anybody's responsibility.
    ///
    /// Part of creation rather than a follow-up call, so that the window
    /// between "machine exists" and "machine has an expiry" is as small as the
    /// provider's API allows. That window is the design's one unrecoverable
    /// state: a machine nothing will ever collect.
    pub expires_at: SystemTime,
    /// Whether this guest may be a linked clone where the provider's storage
    /// allows one, or must always be a whole copy of its template.
    pub clone_mode: CloneMode,
}

/// How a machine is made from its template.
///
/// `Auto` links where the storage can (the chosen place is the template's
/// own storage and that storage snapshots), because a linked clone costs
/// seconds and almost no bytes where a full copy of the same template cost
/// minutes and every byte -- measured at about a terabyte in one day on one
/// consumer SSD, 2027-01-01. `Full` is the override for the cases a copy is
/// right: a session meant to outlive template churn, a tenant measuring
/// disk behavior, or a thin pool running near its edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloneMode {
    #[default]
    Auto,
    Full,
}

impl CloneMode {
    /// From the word a configuration file uses.
    pub fn parse(word: &str) -> std::result::Result<CloneMode, String> {
        match word {
            "auto" => Ok(CloneMode::Auto),
            "full" => Ok(CloneMode::Full),
            other => Err(format!(
                "clone = {other:?} is not a clone mode; write \"auto\" (link where the \
                 storage can) or \"full\" (always a whole copy)"
            )),
        }
    }
}

/// Told which identifier a create is ABOUT TO act on, before it acts.
///
/// A session's record used to be written when `create` returned. A process
/// that died inside the clone -- a closed terminal, a kill, a box going down
/// -- therefore left a machine nothing knew about: it carries no expiry tag
/// yet, so the sweeper never collects it, and with no record `down` has
/// nothing to aim at. The error paths learned to name the machine
/// (`OutcomeUnknown::machine`); a death runs no error path. Only something
/// written BEFORE the clone survives it (issue #35, the 2026-12-31 shape).
///
/// So the provider says which identifier it is about to use, and the caller
/// writes its record then. `claimed` returning an error aborts the create
/// before anything exists under that identifier: a machine that could not be
/// recorded is exactly the machine this exists to prevent, and nothing has
/// been made yet.
///
/// `released` is the collision path: the identifier turned out to be held by
/// something the listing did not show, nothing of ours was made under it,
/// and the provider is moving on to the next one. A record that kept naming
/// it would aim a later `down` at somebody else's machine.
pub trait CreateWatch {
    fn claimed(&self, machine: &MachineRef) -> Result<()>;
    fn released(&self, machine: &MachineRef);
}

/// A caller with nothing to record. The doctor's canary is one: it is made
/// already expired, so the sweeper is its record.
pub struct Unwatched;

impl CreateWatch for Unwatched {
    fn claimed(&self, _: &MachineRef) -> Result<()> {
        Ok(())
    }
    fn released(&self, _: &MachineRef) {}
}

/// A machine the provider is responsible for.
#[derive(Debug, Clone)]
pub struct MachineSummary {
    pub machine: MachineRef,
    pub name: String,
    /// `None` means the machine carries no expiry at all. That is not a
    /// machine with plenty of time left -- it is a machine no sweeper will
    /// ever collect, and it wants a human.
    pub expires_at: Option<SystemTime>,
    pub running: bool,
}

#[derive(Debug)]
pub enum ProviderError {
    /// An invariant refused the operation before any call was made. This is
    /// the provider protecting the cluster from the caller, and it is never a
    /// transient condition to retry.
    Refused(String),
    /// The credential was rejected, or does not carry the needed right.
    Unauthorized(String),
    NotFound(String),
    /// THE OUTCOME IS UNKNOWN AND THE MACHINE MAY EXIST.
    ///
    /// Distinct from every other failure on purpose: the caller must not
    /// respond by destroying things, because it does not know whether there
    /// is anything there. The expiry tag and the sweeper exist for this case.
    ///
    /// NAMED FOR ITS CONTRACT, NOT FOR A CAUSE. It was `Timeout`, and two
    /// different things reach it: an operation still running when we stopped
    /// waiting, and a task whose status could not be READ -- a poll answered
    /// 400 by a node that never ran it. Both leave the same question, "may
    /// the machine exist", which is the only thing a caller acts on, so they
    /// merge on consequence rather than reserving on cause.
    ///
    /// Under the old name a reader met "timeout" before the payload and
    /// re-derived the conflation this merge removes: a 400 is not a timeout,
    /// so an error saying so invites the next person to handle it as a
    /// failure and destroy. A name is read before a payload. The cause --
    /// timeout or unreadable poll, the task handle, the node -- rides in the
    /// message.
    OutcomeUnknown {
        detail: String,
        /// The machine the unknown outcome is about, where one is implicated.
        ///
        /// A clone whose task could not be read may have finished, in which
        /// case a machine with this identifier exists. It carries no expiry
        /// tag yet, so the sweeper will never collect it, and the caller
        /// writes no session record for a create that failed -- between them
        /// that is a machine nothing can reach. The identifier is the one
        /// thing that makes it reachable, so it travels structurally and not
        /// only as prose inside `detail`. `None` where no single machine is
        /// implicated, as with a status poll that has no subject.
        machine: Option<MachineRef>,
    },
    /// The request never got an answer.
    Transport(String),
    /// The provider answered, and the answer was a refusal or a surprise.
    Api {
        status: u16,
        message: String,
    },
    /// The provider's own configuration is wrong or missing.
    Config(String),
}

impl ProviderError {
    /// An unknown outcome that implicates no particular machine.
    pub fn unknown(detail: impl Into<String>) -> Self {
        ProviderError::OutcomeUnknown {
            detail: detail.into(),
            machine: None,
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::Refused(m) => write!(f, "refused: {m}"),
            ProviderError::Unauthorized(m) => write!(f, "not authorized: {m}"),
            ProviderError::NotFound(m) => write!(f, "not found: {m}"),
            ProviderError::OutcomeUnknown { detail, .. } => {
                write!(f, "outcome unknown: {detail}")
            }
            ProviderError::Transport(m) => write!(f, "transport failure: {m}"),
            ProviderError::Api { status, message } => write!(f, "api error {status}: {message}"),
            ProviderError::Config(m) => write!(f, "provider configuration: {m}"),
        }
    }
}

impl std::error::Error for ProviderError {}

pub type Result<T> = std::result::Result<T, ProviderError>;

/// One guest as the site registry declares it: a name somebody chose and a
/// template reference this crate deliberately cannot interpret -- the same
/// opaque string `CreateRequest` carries. A struct rather than a tuple so a
/// transposition is a compile error instead of findings quietly attributed
/// to the wrong guest.
#[derive(Debug, Clone)]
pub struct RegisteredGuest {
    pub name: String,
    pub template: String,
}

/// How one diagnostic check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    /// True but worth a person's attention -- or genuinely unknown, which a
    /// doctor must say rather than dressing "did not check" as Ok.
    Warn,
    Fail,
}

/// One diagnostic finding. The provider authors every word: label and detail
/// may use the provider's own vocabulary freely, because a caller only
/// prints them and branches on `health`. Interpreting the text would move
/// hypervisor knowledge across the seam, so no caller may.
#[derive(Debug, Clone)]
pub struct Finding {
    pub label: String,
    pub health: Health,
    pub detail: String,
}

pub trait Provider {
    /// The name this provider is selected by in site configuration.
    fn name(&self) -> &'static str;

    /// Make a machine from a template, carrying an expiry from the moment it
    /// exists. Implementations that cannot set both atomically should set the
    /// expiry as their very next call, and destroy what they made if that
    /// fails -- they know the identifier, so leaking it would be carelessness.
    ///
    /// `watch.claimed` is called with each identifier BEFORE anything exists
    /// under it, and its error ends the create; `watch.released` follows a
    /// claim the provider abandoned without making anything. See
    /// `CreateWatch` for why the order is the contract.
    fn create(&self, req: &CreateRequest, watch: &dyn CreateWatch) -> Result<MachineRef>;

    /// Where inside its own cluster this provider put the machine, in the
    /// provider's own vocabulary, or `None` where the idea does not apply.
    ///
    /// CORE STORES THIS AND HANDS IT BACK; it never reads it. The string is
    /// the provider's, and a provider that addresses a machine by its
    /// location needs it on the record or a later verb cannot find the
    /// machine again -- see `Session::node`.
    ///
    /// Defaulted, so a provider that places everything in one place need not
    /// mention it.
    fn placed_on(&self, _machine: &MachineRef) -> Option<String> {
        None
    }

    /// Refuse if a RECORDED placement is one this provider no longer offers.
    ///
    /// A session's record says where its machine was put. Configuration can
    /// move under it -- a place removed from the pool, a node taken out of
    /// the cluster -- and then every per-machine call is addressed somewhere
    /// that is no longer ours to address. The dangerous reply is not an
    /// error: it is "no machine there by that name", which reads exactly
    /// like a machine somebody already removed. Acting on that forgets a
    /// session that is still running, or sends a destroy to whatever now
    /// holds that identifier somewhere else.
    ///
    /// So this refuses, naming the place, and the operator decides. Default
    /// `Ok` for a provider where the idea does not apply.
    fn accepts_placement(&self, _placed_on: &str) -> Result<()> {
        Ok(())
    }

    /// Move the expiry. Implementations must preserve any other metadata the
    /// machine carries: this is a shared cluster and reaper is not the only
    /// thing that writes tags.
    fn set_expiry(&self, machine: &MachineRef, at: SystemTime) -> Result<()>;

    fn start(&self, machine: &MachineRef) -> Result<()>;
    fn stop(&self, machine: &MachineRef) -> Result<()>;
    fn destroy(&self, machine: &MachineRef) -> Result<()>;

    /// The machine's address, or `None` if it does not have one yet. Must not
    /// depend on DNS or mDNS.
    fn address(&self, machine: &MachineRef) -> Result<Option<IpAddr>>;

    /// Every machine this provider is responsible for -- which is narrower
    /// than every machine that exists. A provider scoped to part of a shared
    /// cluster reports only its own part.
    fn list(&self) -> Result<Vec<MachineSummary>>;

    /// Whether this machine still bears the name this provider would give a
    /// session called `session`.
    ///
    /// DELIBERATELY NOT "is this still our machine". A provider may have to
    /// bend a session name to something its API accepts, and that bending can
    /// be lossy -- so two different sessions can end up wanting the same
    /// machine name. That makes this sound in ONE DIRECTION ONLY:
    ///
    ///   `Some(false)`  the name does not match, so this is NOT the machine
    ///                  that session was given. The only answer a caller may
    ///                  act destructively on.
    ///   `Some(true)`   consistent. NOT proof, because of the lossiness above.
    ///   `None`         the provider cannot tell, including "no such machine".
    ///
    /// The comparison lives here rather than in the caller because the name
    /// transform is the provider's and nothing outside it should know the
    /// shape. The default implementation declines to answer rather than
    /// vouching for a machine it never looked at.
    /// `bears_name_of`'s question, asked against a summary the caller ALREADY
    /// HOLDS.
    ///
    /// Same three-valued contract and the same one-directional soundness. This
    /// exists because `list` must reconcile EVERY session, and routing each one
    /// through `bears_name_of` would re-fetch the listing per record -- so the
    /// table that is supposed to warn about a reused identifier would cost N
    /// round trips to build, and the cost would be an argument for not building
    /// it. One listing, N comparisons.
    fn summary_bears_name_of(&self, summary: &MachineSummary, session: &str) -> Option<bool> {
        let _ = (summary, session);
        None
    }

    fn bears_name_of(&self, machine: &MachineRef, session: &str) -> Result<Option<bool>> {
        let _ = (machine, session);
        Ok(None)
    }

    /// Everything this provider can check about the site without creating
    /// anything: reachability, credentials, the registered templates, room,
    /// hygiene. Infallible by design -- for a doctor, errors ARE findings,
    /// and an unreachable hypervisor must come back as a Fail line, not
    /// abort the report. The default implementation keeps the trait cheap
    /// for a provider that has not grown diagnostics yet, and says so
    /// honestly rather than answering Ok about nothing.
    fn diagnose(&self, guests: &[RegisteredGuest]) -> Vec<Finding> {
        let _ = guests;
        vec![Finding {
            label: "provider diagnostics".into(),
            health: Health::Warn,
            detail: format!(
                "the {} provider offers no diagnostics; nothing was checked",
                self.name()
            ),
        }]
    }
}
