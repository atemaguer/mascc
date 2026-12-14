#!/bin/sh
# A pre-receive hook for the git host (docs/several-people.md): refuse a push that merges into the
# target (main) a branch the outer landing check rejects (`mascc branch check`). It needs mascc on the host's PATH
# (or MASCC=<command>), and no `mascc setup`, no store: it reads git only (and the branches' summaries,
# refs/mascc/obs/*, when people publish them).
#
# Install: copy it to <bare repository>/hooks/pre-receive and make it executable. This is an example: try it on a
# copy of your repository first. Settings: MASCC (the mascc command), MASCC_BRANCH_TARGET (default main).
#
# For each merge commit the push adds to the target (on its first-parent line), the merged branch (the second parent)
# is checked against the target as it was just before (the first parent). Pushes to other branches pass.

MASCC=${MASCC:-mascc}
TARGET=${MASCC_BRANCH_TARGET:-main}
zero=0000000000000000000000000000000000000000
status=0
while read -r old new ref; do
    [ "$ref" = "refs/heads/$TARGET" ] || continue
    [ "$new" = "$zero" ] && continue # the target is deleted: not ours to judge
    [ "$old" = "$zero" ] && continue # the target is created
    for m in $(git rev-list --first-parent --merges "$old..$new"); do
        if ! $MASCC branch check "$m^2" --target "$m^1" --offline; then
            echo "mascc: the merge $m into $TARGET is refused: merge $TARGET into the branch, fix what is listed above, and push again." >&2
            status=1
        fi
    done
done
exit $status
