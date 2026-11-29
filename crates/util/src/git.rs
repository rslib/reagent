//! The environment of a git command.

/// The variables that point git at a repo, its index or its work tree. A hook
/// or `git rebase --exec` sets some of them, and a git command that inherits
/// them works on that repo whatever folder it runs in.
pub const REPO_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];
