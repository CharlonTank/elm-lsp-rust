#!/bin/bash
# Install a pre-commit hook that runs every suite and stops the commit when one fails

set -e

cd "$(dirname "${BASH_SOURCE[0]}")/.."
# In a git worktree .git is a file, and the hooks are the main checkout's
HOOK="$(git rev-parse --git-common-dir)/hooks/pre-commit"

cat > "$HOOK" << 'EOF'
#!/bin/bash
# elm-lsp-rust pre-commit hook. Git starts it at the top of the checkout that commits.

set -e

# Git says with these variables which repository commits. The tests make repositories of their own.
unset $(git rev-parse --local-env-vars)

cargo build --release --locked
cargo test --release --locked
node tests/run_tests.mjs
node tests/test_meetdown_comprehensive.mjs
node --test tests/*.test.mjs
EOF

chmod +x "$HOOK"
echo "Installed $HOOK. It runs every suite before each commit and stops the commit when one fails."
