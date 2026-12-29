//! Home of the [`GitSource`].
//!
//! Apparently, the most important type in this module is [`GitSource`].
//! [`utils`] provides libgit2 utilities like fetch and checkout, whereas
//! [`oxide`] is the counterpart for gitoxide integration. [`known_hosts`]
//! is the mitigation of [CVE-2022-46176].
//!
//! [CVE-2022-46176]: https://blog.rust-lang.org/2023/01/10/cve-2022-46176.html

pub(crate) use self::cache::CheckoutLinks;
pub use self::source::GitSource;
pub use self::utils::{GitCheckout, GitDatabase, GitRemote, fetch, resolve_ref};

pub(crate) use self::cli::{in_git_repo_with_cli, should_detect_repo_with_cli};
mod cache;
mod cli;
mod known_hosts;
mod libgit2;
mod oxide;
mod source;
mod utils;

// Initializing libgit2 can load the entire system certificate bundle.
// The CLI sets its process-wide repository policy once, just before the
// first repository is used. Library callers retain their own policy.
static CLI_INITIALIZER: std::sync::OnceLock<std::sync::LazyLock<()>> = std::sync::OnceLock::new();

/// Register the Cargo binary's libgit2 policy before dispatching a command.
#[doc(hidden)]
pub fn set_cli_initializer(init: fn()) {
    CLI_INITIALIZER
        .set(std::sync::LazyLock::new(init))
        .expect("Cargo CLI initialized twice");
}

pub(crate) fn init_repository_access() {
    if let Some(init) = CLI_INITIALIZER.get() {
        std::sync::LazyLock::force(init);
    }
}

/// For `-Zgitoxide` integration.
pub mod fetch {
    use crate::GlobalContext;
    use crate::workspace::features::GitFeatures;

    /// The kind remote repository to fetch.
    #[derive(Debug, Copy, Clone)]
    pub enum RemoteKind {
        /// A repository belongs to a git dependency.
        GitDependency,
        /// A repository belongs to a Cargo registry.
        Registry,
    }

    impl RemoteKind {
        /// Obtain the kind of history we would want for a fetch from our remote knowing if the target repo is already shallow
        /// via `repo_is_shallow` along with gitoxide-specific feature configuration via `config`.
        /// `rev_and_ref` is additional information that affects whether or not we may be shallow.
        pub(crate) fn to_shallow_setting(
            &self,
            repo_is_shallow: bool,
            gctx: &GlobalContext,
        ) -> gix::remote::fetch::Shallow {
            let has_feature = |cb: &dyn Fn(GitFeatures) -> bool| {
                gctx.cli_unstable()
                    .git
                    .map_or(false, |features| cb(features))
            };

            // maintain shallow-ness and keep downloading single commits, or see if we can do shallow clones
            if !repo_is_shallow {
                match self {
                    RemoteKind::GitDependency if has_feature(&|features| features.shallow_deps) => {
                    }
                    RemoteKind::Registry if has_feature(&|features| features.shallow_index) => {}
                    _ => return gix::remote::fetch::Shallow::NoChange,
                }
            };

            gix::remote::fetch::Shallow::DepthAtRemote(1.try_into().expect("non-zero"))
        }
    }

    pub type Error = gix::Error;
}
