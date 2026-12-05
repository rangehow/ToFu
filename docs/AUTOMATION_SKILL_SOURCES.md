# Owned automation skill sources

Responsibility: explicit provider settings, bounded provider transport, complete
private packages and their durable artifact boundary. The resident dispatches
`skills.check` and `skills.activate` under
`packages/tofu-core-rs/src/engine/serve/automation/`. [Skill ownership](modules/skills.md)
defines ordinary installed packages and execution policy.

Authorities: [source policy](../contracts/automation_skill_sources_v1.json),
[management DTOs](../contracts/automation_management_v1.schema.json) and
[storage operations](../contracts/automation_storage_v1.schema.json).

## Source configuration

`GET/PUT /api/v4/automations/skill-source` reads or revises the authenticated
owner/tenant's mtskills binding. Reads require `automations:read`; updates also
require `automations:manage` and `skills:install`. The closed request chooses an
allowlisted environment, active state, expected revision and stable request ID.
Omitting the credential retains its version; null explicitly removes it.
An active binding requires a sealed credential. Public responses contain only
configuration state, revision and timestamps, never token, reference or seal.
The HTTP projection uses the Rust skills domain to validate the closed source
record against the authenticated owner and tenant before exposing that state.

`automation.skills.source.update` atomically preserves immutable identity and
created time, applies revision CAS and returns the original semantic result on
an identical request. Its result has exactly `version`, `value` and
`updated_at_ms` in native TofuDB and the SQL Sidecar. Generic record mutation
cannot overwrite or delete this reserved namespace. Retirement stops new source
access while retaining previously accepted user state.

## Credential lifecycle

Problem: mutable credentials let a competing write or retry change the secret
behind an accepted source revision. Decision: stage an unpredictable private
vault version, bind its content seal to owner/tenant, and atomically select the
reference in storage. Alternatives: overwriting a deterministic vault key races
with active readers; copying plaintext into storage exposes it through records.

The existing encrypted vault owns key material and its 128-entry quota.
Cross-process creation, updates and deletion use its atomic JSON lock; staged
creation never overwrites. Identical requests hash the content seal rather than
the random reference, so concurrent duplicates select the first accepted version.
Already accepted replay allocates nothing, including when the vault is full.
Definite rejection deletes only that caller's stage. Unknown acknowledgements
retain it until a later authoritative revision proves its CAS cannot win.
Cleanup never deletes the current reference. Generic credential HTTP listing,
reveal, update and deletion exclude this managed namespace; generic prompt and
subprocess credential discovery already exclude skill-scoped entries.

Provider access requires `skills:read`, the current owned active binding and an
exact vault lookup whose token still matches its stored private seal. No ambient
token, personal legacy entry or interactive login supplies missing authority.

## Provider and artifact boundaries

Metadata runs installed CLI read commands through the compiled Node bootstrap.
The native host admits the provider origin through the shared route policy and
requires a preferred direct route for this CLI transport. Credentials enter via
a private descriptor outside OS argv. The process has a
private home, temporary directory and empty SSO cache, bounded output and an
absolute deadline. Cancellation kills the private Linux process group, reaps
the leader and waits for live descendants before removing those directories.
This port currently requires Linux process observation; it has no unsafe fallback.

The native network host downloads archives from the provider's registered HTTPS
origin through its exact route client. It enforces the archive byte and deadline
contracts, rejects redirects, and returns the complete file's size and digest.
The resident verifies that receipt, then the installation owner validates ZIP
policy, unambiguous guide/frontmatter and every resource seal in private staging.

The Rust `SkillArtifactStore` in the knowledge-studio skills domain copies
every sealed file into an explicit private owned
scope, verifies copied bytes, fsyncs files and directories, then atomically
publishes immutable content. Its manifest lives beside the package. Linux
publishes with an atomic no-replace rename. A concurrent publisher reuses the
winner only after verifying the complete scoped bytes and syncing the directory.
An invalid guide or changed package fails closed.
Deployment supplies package and volume-headroom bounds. Promotion alone grants
no database acceptance, activation, filesystem writes in a project or script
execution. Durable accepted artifacts are never implicitly reclaimed here.

Persistent growth includes every sealed resource plus the adjacent manifest;
deduplication adds no content bytes for an already verified scoped digest.
The executable 10 MiB capacity fixture preserves 10,485,842 content bytes plus
a 449-byte manifest and measures allocated file bytes separately from logical
bytes. Copying streams through 64 KiB buffers; bounded manifests scale with file
count. Headroom is checked before copying and again before publication. This
helper starts no resident worker or discovery loop; application composition owns
launch-derived concurrency and persistent acceptance budgets.

The check step stores its sealed snapshot with fenced run progress. The previous
accepted inventory for the same definition and step supplies its baseline. The
snapshot identity covers every package revision and file digest, so changed
resource bytes trigger activation even when the guide version stays the same.
An approved activation verifies the frozen bytes of the matching snapshot from
the same run. Bundled scripts remain data throughout acquisition and activation.

Transfers use the resident scratch lease and process identity. The network host
requires the lease to belong to the selected owner. Temporary archive, unpacked
package and CLI files are removed at the end of the transfer. A later worker
reclaims a dead worker's scratch after checking for live process references.

An Agent can select an exact snapshot from a completed activation in its frozen
dependency chain. Both storage authorities check that dependency when admitting
the Agent Attempt. The execution host rechecks the scoped run and complete
package seals before model entry. UTF-8 package members enter the metered model
context alongside the objective. Binary members are identified by size and digest,
and the package grants no tool or script execution capability.

An Agent can also select enabled MCP servers in its owner's Settings with
`targetMcpIds`. The resident exposes the selected servers' enabled read-only
declarations. The MCP host checks the same Settings row and exact tool schema
again at transport entry. Model rounds and reads share the run deadline, and
every model round draws from the same admitted token allowance.
`result.verify` accepts a namespaced MCP tool identity for an `mcp_contract`
check. Its evidence is the completed read event from the exact producer
Attempt. Later Settings changes do not alter the historical witness.

`make test-skill-runtime` exercises the private Node subprocess and both selected
storage authorities using local provider fixtures. The native MCP tests cover
route admission, private staging and exact archive publication.
