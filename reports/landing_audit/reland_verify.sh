#!/usr/bin/env bash
# Mechanical re-verification of the landing claims in
# reports/landing_audit/data/claims_verdicts.tsv.
#
# For each claim row we run, IN THE OWNING REPOSITORY (the `project` column):
#   git cat-file -t <head>                 object exists?
#   git merge-base --is-ancestor <head> <target>   exit 0 => head really is in the target
#   git rev-list --count <target>..<head>  commits the claim carries beyond the target
#   git diff --name-only <target>...<head> | wc -l  files that are NOT in the target
# and, literally as the assignment asked, the same ancestry test against ToFu's `main`
# (which is only meaningful for rows owned by ToFu itself).
set -u
TOFU=/mnt/rangehow/github-recovery-2026-11/ToFu
TSV=${1:-$TOFU/reports/landing_audit/data/claims_verdicts.tsv}
cd "$TOFU" || exit 1
TOFU_MAIN=$(git rev-parse main)
printf 'sha\tasgn\tproject\tbranch\tclaimed_class\tobj_type\tis_ancestor_target_exit\tcommits_ahead_of_target\tfiles_not_in_target\tis_ancestor_ToFu_main_exit\n'
tail -n +2 "$TSV" | while IFS=$'\t' read -r asgn project branch base head landed tip_full tip_short wc_ lc leq til tit lit class title rest; do
  [ -z "${head:-}" ] && continue
  [ "$head" = "-" ] && continue
  if [ "$project" = "-" ]; then project=$TOFU; fi
  if [ ! -d "$project" ]; then
    printf '%s\t%s\t%s\t%s\t%s\tNO_REPO\tNA\tNA\tNA\tNA\n' "$head" "$asgn" "$project" "$branch" "$class"
    continue
  fi
  target=$(git -C "$project" rev-parse --abbrev-ref HEAD 2>/dev/null)
  obj=$(git -C "$project" cat-file -t "$head" 2>/dev/null || echo MISSING)
  if [ "$obj" != commit ]; then
    printf '%s\t%s\t%s\t%s\t%s\t%s\tNA\tNA\tNA\tNA\n' "$head" "$asgn" "$project" "$branch" "$class" "$obj"
    continue
  fi
  git -C "$project" merge-base --is-ancestor "$head" "$target" 2>/dev/null; ia=$?
  ahead=$(git -C "$project" rev-list --count "$target".."$head" 2>/dev/null || echo ERR)
  files=$(git -C "$project" diff --name-only "$target"..."$head" 2>/dev/null | wc -l)
  git -C "$TOFU" merge-base --is-ancestor "$head" "$TOFU_MAIN" 2>/dev/null; iam=$?
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$head" "$asgn" "$project" "$branch" "$class" "$obj" "$ia" "$ahead" "$files" "$iam"
done
