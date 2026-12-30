import { HexString, Pubkey } from "./general";

interface Script {
    code_hash: HexString;
    hash_type: "data" | "type" | "data1" | "data2";
    args: string;
}

interface OpenChannelParams {
    pubkey: Pubkey;
    funding_amount: HexString;
    public?: boolean;
    funding_udt_type_script?: Script;
    shutdown_script?: Script;
    commitment_delay_epoch?: HexString;
    commitment_fee_rate?: HexString;
    funding_fee_rate?: HexString;
    tlc_expiry_delta?: HexString;
    tlc_min_value?: HexString;
    tlc_fee_proportional_millionths?: HexString;
    max_tlc_value_in_flight?: HexString;
    max_tlc_number_in_flight?: HexString;
}
interface OpenChannelResult {
    temporary_channel_id: HexString;
}
interface AbandonChannelParams {
    channel_id: HexString;
}
interface AcceptChannelParams {
    temporary_channel_id: HexString;
    funding_amount: HexString;
    shutdown_script?: Script;
    max_tlc_value_in_flight?: HexString;
    max_tlc_number_in_flight?: HexString;
    tlc_min_value?: HexString;
    tlc_fee_proportional_millionths?: HexString;
    tlc_expiry_delta?: HexString;
}
interface AcceptChannelResult {
    channel_id: HexString;
}
interface ListChannelsParams {
    pubkey?: Pubkey;
    include_closed?: boolean;
    only_pending?: boolean;
}

interface ChannelState {
    state_name: string;
    state_flags: string;
}
interface Channel {
    channel_id: HexString;
    is_public: boolean;
    channel_outpoint: HexString;
    pubkey: Pubkey;
    funding_udt_type_script?: Script;
    state: ChannelState;
    local_balance: HexString;
    offered_tlc_balance: HexString;
    remote_balance: HexString;
    received_tlc_balance: HexString;
    latest_commitment_transaction_hash?: HexString;
    created_at: HexString;
    enabled: boolean;
    tlc_expiry_delta: HexString;
    tlc_fee_proportional_millionths: HexString;
    commitment_delay_epoch?: HexString | null;
    shutdown_transaction_hash?: HexString;
}

interface ShutdownChannelParams {
    channel_id: HexString;
    close_script?: Script;
    fee_rate?: HexString;
    force?: boolean;
}

interface UpdateChannelParams {
    channel_id: HexString;
    enabled?: boolean;
    tlc_expiry_delta?: HexString;
    tlc_minimum_value?: HexString;
    tlc_fee_proportional_millionths?: HexString;
}

/** CKB JSON-RPC Transaction format (used by external funding RPCs). */
interface CkbJsonRpcTransaction {
    version: HexString;
    cell_deps: Array<{ dep_type: string; out_point: { tx_hash: HexString; index: HexString } }>;
    header_deps: HexString[];
    inputs: Array<{ previous_output: { tx_hash: HexString; index: HexString }; since: HexString }>;
    outputs: Array<{
        capacity: HexString;
        lock: Script;
        type?: Script;
    }>;
    outputs_data: HexString[];
    witnesses: HexString[];
}

interface OpenChannelWithExternalFundingParams {
    pubkey: Pubkey;
    funding_amount: HexString;
    public?: boolean;
    funding_udt_type_script?: Script;
    shutdown_script: Script;
    funding_lock_script: Script;
    /** Optional extra cell deps required by funding_lock_script for custom wallet locks. */
    funding_lock_script_cell_deps?: Array<{
        dep_type: string;
        out_point: { tx_hash: HexString; index: HexString };
    }>;
    commitment_delay_epoch?: HexString;
    commitment_fee_rate?: HexString;
    funding_fee_rate?: HexString;
    tlc_expiry_delta?: HexString;
    tlc_min_value?: HexString;
    tlc_fee_proportional_millionths?: HexString;
    max_tlc_value_in_flight?: HexString;
    max_tlc_number_in_flight?: HexString;
}

interface OpenChannelWithExternalFundingResult {
    channel_id: HexString;
    /** Final unsigned funding tx after peer tx collaboration has frozen its structure. */
    unsigned_funding_tx: CkbJsonRpcTransaction;
}

interface SubmitSignedFundingTxParams {
    channel_id: HexString;
    /** Same tx structure as unsigned_funding_tx, with only witnesses/signatures added. */
    signed_funding_tx: CkbJsonRpcTransaction;
}

interface SubmitSignedFundingTxResult {
    channel_id: HexString;
    funding_tx_hash: HexString;
}

interface ListChannelsResult {
    channels: Channel[];
}
export type {
    OpenChannelParams,
    Script,
    OpenChannelResult,
    AbandonChannelParams,
    AcceptChannelParams,
    AcceptChannelResult,
    ListChannelsParams,
    Channel,
    ChannelState,
    ShutdownChannelParams,
    UpdateChannelParams,
    ListChannelsResult,
    CkbJsonRpcTransaction,
    OpenChannelWithExternalFundingParams,
    OpenChannelWithExternalFundingResult,
    SubmitSignedFundingTxParams,
    SubmitSignedFundingTxResult
}
