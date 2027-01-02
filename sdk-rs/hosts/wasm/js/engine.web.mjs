// Each venue loads only its family's engine. Literal imports keep every family
// in its own browser chunk.
import { familyLoader } from './family-loader.mjs';

function importFamily(family) {
  switch (family) {
    case 'apexomni': return import('../pkg/web/apexomni/safe_cex_wasm.js');
    case 'asterdex': return import('../pkg/web/asterdex/safe_cex_wasm.js');
    case 'backpack': return import('../pkg/web/backpack/safe_cex_wasm.js');
    case 'binance': return import('../pkg/web/binance/safe_cex_wasm.js');
    case 'bingx': return import('../pkg/web/bingx/safe_cex_wasm.js');
    case 'bitget': return import('../pkg/web/bitget/safe_cex_wasm.js');
    case 'bitrue': return import('../pkg/web/bitrue/safe_cex_wasm.js');
    case 'bitunix': return import('../pkg/web/bitunix/safe_cex_wasm.js');
    case 'blofin': return import('../pkg/web/blofin/safe_cex_wasm.js');
    case 'bybit': return import('../pkg/web/bybit/safe_cex_wasm.js');
    case 'coinbase': return import('../pkg/web/coinbase/safe_cex_wasm.js');
    case 'cryptocom': return import('../pkg/web/cryptocom/safe_cex_wasm.js');
    case 'derive': return import('../pkg/web/derive/safe_cex_wasm.js');
    case 'grvt': return import('../pkg/web/grvt/safe_cex_wasm.js');
    case 'hyperliquid': return import('../pkg/web/hyperliquid/safe_cex_wasm.js');
    case 'kraken': return import('../pkg/web/kraken/safe_cex_wasm.js');
    case 'kucoin': return import('../pkg/web/kucoin/safe_cex_wasm.js');
    case 'kucoinspot': return import('../pkg/web/kucoinspot/safe_cex_wasm.js');
    case 'lighter': return import('../pkg/web/lighter/safe_cex_wasm.js');
    case 'mexc': return import('../pkg/web/mexc/safe_cex_wasm.js');
    case 'okx': return import('../pkg/web/okx/safe_cex_wasm.js');
    case 'orderly': return import('../pkg/web/orderly/safe_cex_wasm.js');
    case 'paradex': return import('../pkg/web/paradex/safe_cex_wasm.js');
    case 'phemex': return import('../pkg/web/phemex/safe_cex_wasm.js');
    case 'polymarket': return import('../pkg/web/polymarket/safe_cex_wasm.js');
    case 'txflow': return import('../pkg/web/txflow/safe_cex_wasm.js');
    case 'weex': return import('../pkg/web/weex/safe_cex_wasm.js');
    case 'woo': return import('../pkg/web/woo/safe_cex_wasm.js');
  }
}

// The same file each import's own setup would fetch. Literal, so a bundler emits it once.
function fileOf(family) {
  switch (family) {
    case 'apexomni': return new URL('../pkg/web/apexomni/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'asterdex': return new URL('../pkg/web/asterdex/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'backpack': return new URL('../pkg/web/backpack/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'binance': return new URL('../pkg/web/binance/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'bingx': return new URL('../pkg/web/bingx/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'bitget': return new URL('../pkg/web/bitget/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'bitrue': return new URL('../pkg/web/bitrue/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'bitunix': return new URL('../pkg/web/bitunix/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'blofin': return new URL('../pkg/web/blofin/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'bybit': return new URL('../pkg/web/bybit/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'coinbase': return new URL('../pkg/web/coinbase/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'cryptocom': return new URL('../pkg/web/cryptocom/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'derive': return new URL('../pkg/web/derive/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'grvt': return new URL('../pkg/web/grvt/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'hyperliquid': return new URL('../pkg/web/hyperliquid/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'kraken': return new URL('../pkg/web/kraken/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'kucoin': return new URL('../pkg/web/kucoin/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'kucoinspot': return new URL('../pkg/web/kucoinspot/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'lighter': return new URL('../pkg/web/lighter/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'mexc': return new URL('../pkg/web/mexc/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'okx': return new URL('../pkg/web/okx/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'orderly': return new URL('../pkg/web/orderly/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'paradex': return new URL('../pkg/web/paradex/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'phemex': return new URL('../pkg/web/phemex/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'polymarket': return new URL('../pkg/web/polymarket/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'txflow': return new URL('../pkg/web/txflow/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'weex': return new URL('../pkg/web/weex/safe_cex_wasm_bg.wasm', import.meta.url);
    case 'woo': return new URL('../pkg/web/woo/safe_cex_wasm_bg.wasm', import.meta.url);
  }
}

export const loadEngine = familyLoader(importFamily, undefined, fileOf);
