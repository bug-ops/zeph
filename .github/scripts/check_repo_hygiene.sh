#!/usr/bin/env bash
# Repo hygiene gate (#7238): reject added or modified files that are runtime artifacts or
# oversized blobs. Compares HEAD against its first parent (the PR base for the merge commit
# checked out by pull_request runs). Paths allowed to exceed the size limit or match a
# forbidden name go to .github/blob-allowlist.txt (one glob per line, `#` comments).
#
# Usage: check_repo_hygiene.sh [base-rev]   (default: HEAD^1)
#        check_repo_hygiene.sh --self-test
set -euo pipefail

MAX_BYTES=$((1024 * 1024))
ALLOWLIST=".github/blob-allowlist.txt"
FORBIDDEN_RE='(^|/)(audit\.jsonl|\.DS_Store|key\.txt|id_rsa|id_ed25519)$|\.(sqlite|sqlite3|db|db-wal|db-shm|pem|key)$'

allowed() {
  local path="$1" pattern
  [[ -f "$ALLOWLIST" ]] || return 1
  while IFS= read -r pattern; do
    pattern="${pattern%%#*}"
    pattern="${pattern//[[:space:]]/}"
    [[ -z "$pattern" ]] && continue
    # shellcheck disable=SC2254
    case "$path" in $pattern) return 0 ;; esac
  done <"$ALLOWLIST"
  return 1
}

check() {
  local base="$1" failed=0 path size list
  list="$(mktemp)"
  # NUL-separated so non-ASCII or unusual names are never quoted; written to a file first
  # because a failing `git diff` inside process substitution would fail open.
  git diff -z --no-renames --name-only --diff-filter=AM "$base" HEAD >"$list" || { rm -f "$list"; return 2; }
  while IFS= read -r -d '' path; do
    allowed "$path" && continue
    if [[ "$path" =~ $FORBIDDEN_RE ]]; then
      echo "::error file=$path::forbidden runtime artifact or key file (allow-list: $ALLOWLIST)" >&2
      failed=1
      continue
    fi
    size="$(git cat-file -s "HEAD:$path" 2>/dev/null || echo 0)"
    if ((size > MAX_BYTES)); then
      echo "::error file=$path::blob is $size bytes, above the $MAX_BYTES byte limit (allow-list: $ALLOWLIST)" >&2
      failed=1
    fi
  done <"$list"
  rm -f "$list"
  return "$failed"
}

self_test() {
  local dir real_allow
  real_allow="$(git rev-parse --show-toplevel)/$ALLOWLIST"
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' RETURN
  (
    cd "$dir"
    git init -q . && git config user.email t@example.invalid && git config user.name t
    echo base >README && git add README && git commit -qm base
    echo ok >src.rs && git add src.rs && git commit -qm ok
    check HEAD^1 || { echo "FAIL (self-test): clean commit rejected" >&2; exit 1; }
    : >audit.jsonl && echo x >a.sqlite && git add . && git commit -qm bad
    if check HEAD^1 2>/dev/null; then echo "FAIL (self-test): forbidden files accepted" >&2; exit 1; fi
    git rm -q --cached audit.jsonl a.sqlite && rm audit.jsonl a.sqlite
    head -c $((MAX_BYTES + 1)) /dev/zero >big.bin && git add . && git commit -qm big
    if check HEAD^1 2>/dev/null; then echo "FAIL (self-test): oversized blob accepted" >&2; exit 1; fi
    mkdir -p .github && echo 'big.bin # fixture' >"$ALLOWLIST" && git add . && git commit -qm allow
    check HEAD~2 || { echo "FAIL (self-test): allow-listed blob rejected" >&2; exit 1; }
    mkdir -p "dir é" && echo x >"dir é/ünï.sqlite" && git add . && git commit -qm utf8
    if check HEAD^1 2>/dev/null; then echo "FAIL (self-test): non-ASCII forbidden file accepted" >&2; exit 1; fi
    if check no-such-rev 2>/dev/null; then echo "FAIL (self-test): git diff error accepted" >&2; exit 1; fi
  )
  # Real policy: the committed allowlist must let the known large files through and still
  # reject an unlisted blob.
  (
    cd "$dir" && rm -rf ./* .git .github
    git init -q . && git config user.email t@example.invalid && git config user.name t
    mkdir -p .github book/src/assets && cp "$real_allow" "$ALLOWLIST"
    echo base >README && git add . && git commit -qm base
    head -c $((MAX_BYTES + 1)) /dev/zero >CHANGELOG.md
    head -c $((MAX_BYTES * 2)) /dev/zero >book/src/assets/zeph.gif
    git add . && git commit -qm listed
    check HEAD^1 || { echo "FAIL (self-test): real allowlist rejects CHANGELOG.md or zeph.gif" >&2; exit 1; }
    head -c $((MAX_BYTES * 2)) /dev/zero >unlisted.bin
    git add . && git commit -qm unlisted
    if check HEAD^1 2>/dev/null; then echo "FAIL (self-test): unlisted 2 MB blob accepted" >&2; exit 1; fi
  )
  echo "OK: repo hygiene self-test passed"
}

if [[ "${1:-}" == "--self-test" ]]; then
  self_test
  exit 0
fi

cd "$(git rev-parse --show-toplevel)"
check "${1:-HEAD^1}"
echo "OK: no forbidden artifacts or oversized blobs in the diff"
