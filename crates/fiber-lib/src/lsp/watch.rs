use tracing::warn;

use crate::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use crate::fiber_types::{ChannelState, Hash256, SettlementData};
use crate::store::{NodeNamespace, Store};
use crate::watchtower::WatchtowerStore;

use super::{tenant_watchtower_node_id, HostedTenantRecord};

/// Returns `true` when a channel has reached a terminal closed state that no longer
/// requires on-chain settlement monitoring.
///
/// Force-closed channels in `Closed(WAITING_ONCHAIN_SETTLEMENT)` return `false` so
/// watchtower registration can still be restored until settlement completes.
pub(super) fn is_permanently_closed(channel: &ChannelActorState) -> bool {
    matches!(channel.state, ChannelState::Closed(_)) && !channel.is_waiting_onchain_settlement()
}

/// Create the host watchtower row for a hosted private channel if it is missing.
///
/// Existing rows are left unchanged so later revocation and signer state survive
/// a repeated ChannelOnline. Evicting the tenant runtime must not call this with
/// a remove.
pub fn ensure_hosted_watch_channel(
    events: &crate::signing::SigningEvents,
    store: &Store,
    tenant: &HostedTenantRecord,
    channel_id: Hash256,
    quotas: &crate::lsp_config::WatchtowerQuotas,
) -> Result<(), String> {
    let node_id = tenant_watchtower_node_id(&tenant.tenant_pubkey);
    if store.get_watch_channel(&node_id, &channel_id).is_some() {
        return Ok(());
    }

    let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant.tenant_id.as_str()));
    let tenant_state = tenant_store.get_channel_actor_state(&channel_id);
    let host_state = store.get_channel_actor_state(&channel_id);
    // Do not resurrect a watchtower row for a permanently closed channel, while
    // retaining watchtower protection for `ShuttingDown` and
    // `Closed(WAITING_ONCHAIN_SETTLEMENT)`.
    if tenant_state.as_ref().is_some_and(is_permanently_closed)
        || host_state.as_ref().is_some_and(is_permanently_closed)
    {
        return Ok(());
    }
    if let Some(state) = tenant_state {
        let snapshot = state.hosted_watch_channel_snapshot()?;
        let signing_scope = events.watchtower(&node_id);
        let signing_update = signing_scope.prepare_created(channel_id);
        if store.insert_watch_channel_checked(
            node_id,
            channel_id,
            snapshot.funding_udt_type_script,
            snapshot.keys,
            snapshot.settlement_data,
            snapshot.channel_features,
            quotas,
        )? {
            signing_update.publish();
        }
        return Ok(());
    }

    let Some(state) = host_state else {
        warn!(
            tenant_id = %tenant.tenant_id,
            %channel_id,
            "Cannot ensure hosted watch: channel state is not in the host store"
        );
        return Ok(());
    };
    let snapshot = state.hosted_watch_channel_snapshot()?;
    if !snapshot.settlement_data.tlcs.is_empty() {
        warn!(
            tenant_id = %tenant.tenant_id,
            %channel_id,
            "Cannot invert a Public T settlement that still has pending TLCs"
        );
        return Ok(());
    }
    let signing_scope = events.watchtower(&node_id);
    let signing_update = signing_scope.prepare_created(channel_id);
    if store.insert_watch_channel_checked(
        node_id.clone(),
        channel_id,
        snapshot.funding_udt_type_script,
        // Public T watches this channel from the other side and never holds the
        // settlement secret.
        snapshot.keys.inverted(),
        invert_empty_settlement(snapshot.settlement_data),
        snapshot.channel_features,
        quotas,
    )? {
        signing_update.publish();
    }
    Ok(())
}

fn invert_empty_settlement(data: SettlementData) -> SettlementData {
    SettlementData {
        local_amount: data.remote_amount,
        remote_amount: data.local_amount,
        tlcs: Vec::new(),
    }
}
