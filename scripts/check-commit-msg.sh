#!/usr/bin/env bash
# Validate a commit subject against Conventional Commits 1.0.0.
#
# Releases are cut by release-please, which reads commit subjects to pick the next version and write the
# changelog. A subject it cannot parse never reaches the release notes, so it is refused here.
#
# Usage: check-commit-msg.sh <path-to-COMMIT_EDITMSG>
set -euo pipefail

msg_file="${1:?usage: check-commit-msg.sh <commit-msg-file>}"
subject="$(grep -v '^#' "$msg_file" | sed '/^[[:space:]]*$/d' | head -n 1)"

if [ -z "$subject" ]; then
	echo "[commit-msg] refusing an empty commit subject" >&2
	exit 1
fi

# Subjects git writes itself during merge, revert and autosquash.
case "$subject" in
Merge* | Revert* | fixup!* | squash!* | amend!*) exit 0 ;;
esac

# Keep in sync with changelog-sections in release-please-config.json; `deps` is Dependabot's prefix.
types='build|chore|ci|deps|docs|feat|fix|perf|refactor|revert|style|test'
pattern="^(${types})(\([a-z0-9._/-]+\))?!?: .+"

if [[ ! "$subject" =~ $pattern ]]; then
	cat >&2 <<MSG
[commit-msg] subject is not a Conventional Commit:

    $subject

Expected: <type>[(scope)][!]: <description>
  types  ${types//|/, }
  scope  optional, lowercase: index, imap, http, ocr, cli, ...
  !      breaking change (major version)

Examples:
  feat(index): link emails that share an invoice number
  fix(imap): keep the label cache across reconnects
  docs: explain the OAuth scopes
MSG
	exit 1
fi

if [ "${#subject}" -gt 72 ]; then
	echo "[commit-msg] subject is ${#subject} chars; keep it under 72" >&2
	exit 1
fi
