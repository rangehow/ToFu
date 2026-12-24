# Channel Routes & Multi-Owner Supervisor (`packages/tofu-front-rs/host/src/routes/channels/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md). Authority spec: [`docs/CHANNELS.md`](../../../../../../docs/CHANNELS.md).

## Scope

HTTP routes, multi-owner Rust `ChannelSupervisor`, inbound human/event
delivery, routed egress, and platform adapters over `channels.v1` storage.

## 1-hop module map

- `supervisor.rs` — multi-owner runtime supervisor hosting inbound loops and canonical `channels.v1` outbox draining.
- `inbound_delivery.rs` — inbound message normalization, human-author attribution, steer/queue ingress, and standing-instruction matching.
- `egress.rs` & `bridge_common.rs` — routed outbound HTTP over `tofu-core-utils::network_auth`, shared `ExpiringTokenCache`, and proxy-HTML `Unavailable` classification.
- `owner_progress.rs` — live owner IM progress reporting and C15 plain-language gate integration.
- Platform bridges: `wechat.rs`, `wechat_bridge.rs`, `wecom_bridge.rs`, `qq_bridge.rs`, `feishu_bridge.rs`, `telegram_bridge.rs`, `webhook_bridge.rs`, `github_bridge.rs` (plus `protocol_bridge.rs` / `protocol_host.rs` for `channel_protocol_v1`).

## Verification

```sh
cargo test --locked --offline -p tofu-front-host --lib routes::channels::
cargo test --locked --offline -p tofu-channels-router
```
