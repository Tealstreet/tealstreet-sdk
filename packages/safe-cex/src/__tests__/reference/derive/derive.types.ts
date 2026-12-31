export const DERIVE_MAINNET_REST_URL = 'https://api.derive.xyz/v3';
export const DERIVE_TESTNET_REST_URL = 'https://testnet.api.derive.xyz/v3';
export const DERIVE_MAINNET_WS_URL = 'wss://api.derive.xyz/v3/ws';
export const DERIVE_TESTNET_WS_URL = 'wss://testnet.api.derive.xyz/v3/ws';

// Derive's only candle periods, in seconds; every other interval refuses before a request.
export const DERIVE_CANDLE_PERIODS: Readonly<Record<string, number>> = {
  '1m': 60,
  '5m': 300,
  '15m': 900,
  '30m': 1800,
  '1h': 3600,
  '4h': 14400,
  '8h': 28800,
  '1d': 86400,
  '1w': 604800,
};
export const DERIVE_CANDLE_POLL_MS = 10_000;

export type DeriveDecimal = string | number | null | undefined;

export interface DeriveInstrument {
  instrument_type: string;
  instrument_name: string;
  is_active: boolean;
  base_currency: string;
  quote_currency: string;
  tick_size: DeriveDecimal;
  amount_step: DeriveDecimal;
  minimum_amount: DeriveDecimal;
  maximum_amount: DeriveDecimal;
  maker_fee_rate: DeriveDecimal;
  taker_fee_rate: DeriveDecimal;
  base_fee: DeriveDecimal;
  base_asset_address: string;
  base_asset_sub_id: string;
  risk_universe_id?: number;
  option_details?: {
    index: string;
    expiry: number;
    strike: DeriveDecimal;
    option_type: string;
    settlement_price?: DeriveDecimal;
  } | null;
  perp_details?: {
    srm_perp_margin_requirements?: { im_perp_req?: DeriveDecimal; max_leverage?: DeriveDecimal } | null;
  } | null;
}

export interface DeriveInstrumentPage {
  instruments: DeriveInstrument[];
  pagination?: { count: number; num_pages: number };
}

export interface DeriveSlimTicker {
  t?: number;
  a?: DeriveDecimal;
  A?: DeriveDecimal;
  B?: DeriveDecimal;
  option_pricing?: Partial<Record<'i' | 'bi' | 'ai' | 'f' | 'd' | 'g' | 't' | 'v' | 'r', DeriveDecimal>> | null;
  b?: DeriveDecimal;
  M?: DeriveDecimal;
  I?: DeriveDecimal;
  f?: DeriveDecimal;
  stats?: { c?: DeriveDecimal; v?: DeriveDecimal; oi?: DeriveDecimal; p?: DeriveDecimal } | null;
  /** The lowest and highest price an order may carry now; a market order's limit. */
  minp?: DeriveDecimal;
  maxp?: DeriveDecimal;
}

export interface DeriveCandle {
  timestamp: number;
  open_price: DeriveDecimal;
  high_price: DeriveDecimal;
  low_price: DeriveDecimal;
  close_price: DeriveDecimal;
  volume_contracts: DeriveDecimal;
}

export interface DeriveBookSnapshot {
  instrument_name: string;
  publish_id: number;
  bids: Array<[string, string]>;
  asks: Array<[string, string]>;
}
