# MIRA independence

EpiScience never depends on MIRA. This is the kernel's rule
([mira-independence.md](https://github.com/epigraph-io/epigraph/blob/main/docs/architecture/mira-independence.md)
in EpiGraph), applied to this repository:

- the crates, the skill prompts, the migrations and the scripts name no MIRA
  IRI or term, and never fetch a MIRA context or shape at run time;
- a MIRA adapter (the `mira-bridge` package) lives in its own package or
  repository. It reaches EpiGraph and EpiScience only through their public REST
  and MCP APIs and maps MIRA records onto native kinds. No table, column,
  route or tool here is keyed to MIRA;
- the workspace never depends on the adapter, so the build and the full test
  suite always run without it.

## The check

`.github/scripts/mira-independence-lint.py` reports, per file and line:

| Class | Pattern |
|-------|---------|
| M1 | `mira-science`, any case, any suffix: the vocabulary namespace, or a fetch from its source organisation |
| M2 | `mira:`, lowercase, not after a letter, digit, `_`, `.` or `-`: a prefixed name or a prefix declaration |
| M3 | `discoursegraphs.com` or `dg_base`, any case: the base vocabulary MIRA builds on |
| M4 | `mira-bridge` or `mira_bridge`, any case, any suffix: a dependency on the adapter, an import, a path |

The bare word "mira" is not a finding. The patterns are the kernel lint's; a
change to one belongs in both repositories.

It reads every tracked file except the prose that states the rule and the lint
itself: Markdown under `docs/` and at the repository root, and `.github/`.

CI runs it as the first step of the `test` job, before the build, through
`.github/scripts/tests/test_mira_independence_lint.py`. To run it locally, from
the repository root:

```
python3 .github/scripts/mira-independence-lint.py
```

Fix a finding by moving the code to the adapter's side, not by widening the
exclusions. If a pattern matches something that is not MIRA, narrow the pattern
and add the case to the tests in the same change.
