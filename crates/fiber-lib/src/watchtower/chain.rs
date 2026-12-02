use ckb_jsonrpc_types::{
    BlockNumber, CellWithStatus, HeaderView, JsonBytes, OutPoint, OutputsValidator, Timestamp,
    Transaction, TransactionWithStatusResponse, Uint32,
};
use ckb_sdk::{
    rpc::ckb_indexer::{Cell, Order, Pagination, SearchKey, Tx},
    traits::CellCollector,
    CkbRpcClient, RpcError,
};
use ckb_types::{packed::Script, H256};

use crate::ckb::config::{new_default_cell_collector, CKB_RPC_TIMEOUT};

macro_rules! watchtower_chain {
    ($(fn $method:ident($($arg:ident: $arg_type:ty),*) -> $result:ty;)+) => {
        #[async_trait::async_trait]
        pub trait WatchtowerChain: Send + Sync {
            fn can_submit(&self) -> bool { true }
            fn as_rpc_client(&self) -> Option<&CkbRpcClient> { None }
            fn cell_collector(&self) -> Box<dyn CellCollector + Send> {
                unimplemented!("WatchtowerChain::cell_collector is only available on PeriodicCheck backends")
            }

            $(async fn $method(&self, $($arg: $arg_type),*) -> Result<$result, RpcError>;)+
        }

        #[async_trait::async_trait]
        impl WatchtowerChain for CkbRpcClient {
            fn as_rpc_client(&self) -> Option<&CkbRpcClient> {
                Some(self)
            }

            $(async fn $method(&self, $($arg: $arg_type),*) -> Result<$result, RpcError> {
                CkbRpcClient::$method(self, $($arg),*)
            })+
        }

        pub(super) struct RpcWatchtowerChain {
            rpc_url: String,
            client: CkbRpcClient,
        }

        impl RpcWatchtowerChain {
            pub(super) fn new(rpc_url: String) -> Self {
                // One client for the round: building one loads the TLS root store (~6 ms CPU).
                let client = CkbRpcClient::with_builder(&rpc_url, |builder| {
                    builder.timeout(CKB_RPC_TIMEOUT).no_proxy()
                })
                .expect("create ckb rpc client should not fail");
                Self { rpc_url, client }
            }
        }

        #[async_trait::async_trait]
        impl WatchtowerChain for RpcWatchtowerChain {
            fn as_rpc_client(&self) -> Option<&CkbRpcClient> {
                Some(&self.client)
            }

            fn cell_collector(&self) -> Box<dyn CellCollector + Send> {
                // Each cell it picks is held at once, so an opening cannot pick it meanwhile (`held_cells`).
                Box::new(crate::ckb::held_cells::TakingCollector::new(
                    new_default_cell_collector(&self.rpc_url),
                    crate::ckb::held_cells::Taker::Watchtower,
                    self.rpc_url.clone(),
                ))
            }

            $(async fn $method(&self, $($arg: $arg_type),*) -> Result<$result, RpcError> {
                CkbRpcClient::$method(&self.client, $($arg),*)
            })+
        }
    };
}

watchtower_chain! {
    fn get_transaction(hash: H256) -> Option<TransactionWithStatusResponse>;
    fn get_tip_header() -> HeaderView;
    fn get_header_by_number(number: BlockNumber) -> Option<HeaderView>;
    fn get_block_median_time(hash: H256) -> Option<Timestamp>;
    fn get_live_cell(outpoint: OutPoint, with_data: bool) -> CellWithStatus;
    fn get_cells(key: SearchKey, order: Order, limit: Uint32, after: Option<JsonBytes>) -> Pagination<Cell>;
    fn get_transactions(key: SearchKey, order: Order, limit: Uint32, after: Option<JsonBytes>) -> Pagination<Tx>;
    fn send_transaction(tx: Transaction, validator: Option<OutputsValidator>) -> H256;
}

pub(super) async fn find_funding_spend(
    chain: &(impl WatchtowerChain + ?Sized),
    lock: &Script,
) -> Result<Option<H256>, RpcError> {
    use crate::ckb::client::{first_input_tx_hash, new_shutdown_tx_search_key};

    let key = new_shutdown_tx_search_key(lock);
    let mut after = None;
    loop {
        let page = chain
            .get_transactions(key.clone(), Order::Desc, 100u32.into(), after)
            .await?;
        if page.objects.is_empty() {
            return Ok(None);
        }
        if let Some(hash) = first_input_tx_hash(&page.objects) {
            return Ok(Some(hash));
        }
        after = Some(page.last_cursor);
    }
}
