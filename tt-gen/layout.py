"""Where tt-cache keeps what it writes while it runs, relative to .turboturbo/.

Prettier, ESLint, TypeScript and most other tools skip a folder called node_modules, at any depth, and few of them read the .gitignore
next to it.  So everything that is not committed and not hashed goes below LOCAL: state/ (this run and the ledger), shared/ (build
folders), pkgs/<slug>/work/ (scratch), turbo-cache/ and runs/.  It stays in the checkout: a sandbox can write there and `git clean`
removes it.  .turboturbo/state/ keeps only the files Turborepo hashes (fp, locks, docs, installed), because a root project's inputs leave out
every node_modules."""
LOCAL = "local/node_modules"
HASHED = ("fp", "locks", "docs", "installed")
