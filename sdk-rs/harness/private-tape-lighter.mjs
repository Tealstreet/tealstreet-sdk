// Documented Lighter perps payloads, public offline scalar key, no live credentials.
// https://apidocs.lighter.xyz/docs/websocket-reference and checked-in SDK tx schema.
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { parseArgs } from 'node:util';
const {values}=parseArgs({options:{venue:{type:'string',default:'lighter'},testnet:{type:'boolean',default:false},out:{type:'string'}}});
if (!['lighter','lighter-robinhood'].includes(values.venue)) throw new Error('Expected lighter or lighter-robinhood');
const robinhood=values.venue==='lighter-robinhood';
const REST=robinhood ? `https://api.rh${values.testnet?'-testnet':''}.lighter.xyz` : values.testnet?'https://testnet-api.lighter.xyz':'https://mainnet.zklighter.elliot.ai';
const WS=robinhood?REST.replace('https:','wss:')+'/stream':values.testnet?'wss://testnet.zklighter.elliot.ai/stream':'wss://mainnet.zklighter.elliot.ai/stream';
const out=values.out??`sdk-rs/harness/tapes/${values.venue}${values.testnet?'-testnet':''}-private.jsonl`;
// TS attributes Robinhood to 47296 on both networks, zkLighter only on mainnet (158385).
const integrator=robinhood?47296:158385;
const attributed=robinhood||!values.testnet;
const EPOCH=1792454400000;
const records=[{t:0,type:'meta',venue:values.venue,private:true,epoch:EPOCH},{t:0,type:'config',private:true,options:{testnet:values.testnet,key:'',secret:'01'+'00'.repeat(39),applicationId:'42',apiKeyIndex:'3'}}];
let time=0;
const http=(method,path,body,requestBody,extra={})=>records.push({t:0,type:'http',method,url:REST+path,status:200,body:JSON.stringify(body),...(requestBody===undefined?{}:{requestBody}),...extra});
const ws=(socket,message,t)=>{time=t??time+400;records.push({t:time,type:'ws',socket,url:WS,text:JSON.stringify(message)});};
const command=(body)=>{time+=400;records.push({t:time,type:'command',...body});};
const market=(market_id,symbol,size,price)=>({market_id,symbol,status:'active',market_type:'perp',supported_size_decimals:size,supported_price_decimals:price,min_base_amount:'0.001',min_quote_amount:'1',order_quote_limit:'1000000',min_initial_margin_fraction:500,maintenance_margin_fraction:250,market_config:{market_margin_mode:0}});
http('GET','/api/v1/orderBookDetails',{code:200,order_book_details:[market(1,'ETH',3,2),market(2,'BTC',4,1)]});
const stats=[{market_id:1,symbol:'ETH',last_trade_price:'100',mark_price:'100',index_price:'100',best_bid_price:'99',best_ask_price:'101',current_funding_rate:'0.0012',funding_rate:'0.0008',daily_base_token_volume:100,daily_quote_token_volume:10000},{market_id:2,symbol:'BTC',last_trade_price:'200',mark_price:'200',index_price:'200',best_bid_price:'199',best_ask_price:'201',daily_base_token_volume:50,daily_quote_token_volume:10000}];
http('GET','/api/v1/exchangeStats',{code:200,order_book_stats:stats});
const position=(leverage=10,margin_mode=0)=>({market_id:1,symbol:'ETH',position:'2',sign:1,avg_entry_price:'100',unrealized_pnl:'0',realized_pnl:'0',initial_margin_fraction:10000/leverage,margin_mode,liquidation_price:'50'});
const account=(leverage=10,margin_mode=0)=>({code:200,accounts:[{index:42,collateral:'1000',total_asset_value:'1000',available_balance:'980',positions:[position(leverage,margin_mode)],approved_integrators:[{account_index:integrator,approval_expiry:EPOCH+365*86400_000,max_perps_maker_fee:10000,max_perps_taker_fee:10000,max_spot_maker_fee:0,max_spot_taker_fee:0}]}]});
http('GET','/api/v1/account?by=index&value=42',account());
http('GET','/api/v1/accountLimits?account_index=42',{code:200,user_tier_name:'premium',user_tier:1});
http('GET','/api/v1/nextNonce?account_index=42&api_key_index=3',{code:200,nonce:7});
const row=(id,extra={})=>({order_index:String(id),order_id:String(id),client_order_index:id,market_id:1,symbol:'ETH',status:'open',type:'limit',time_in_force:1,is_ask:false,initial_base_amount:'0.25',filled_base_amount:'0',remaining_base_amount:'0.25',price:'90',reduce_only:false,updated_at:EPOCH+time,...extra});
const open=(orders,afterCommand=0,availableAt=0)=>http('GET','/api/v1/accountActiveOrders?account_index=42&market_id=255',{code:200,orders},undefined,{afterCommand,availableAt});
open([row(7001)]);
const orderInfo=(price,amount,type=0,tif=1,ask=0,reduce=0,trigger=0)=>({AccountIndex:42,ApiKeyIndex:3,MarketIndex:1,ClientOrderIndex:123,BaseAmount:amount,Price:price,IsAsk:ask,Type:type,TimeInForce:tif,ReduceOnly:reduce,TriggerPrice:trigger,OrderExpiry:1,ExpiredAt:1,Nonce:0,Sig:'placeholder',...(attributed?{L2TxAttributes:{1:integrator,2:250,3:0}}:{})});
const write=(type,info,nonce)=>http('POST','/api/v1/sendTx',{code:200,tx_hash:'offline-tx-'+nonce},new URLSearchParams({tx_type:String(type),tx_info:JSON.stringify({...info,Nonce:nonce})}).toString());
const cancel=(id,nonce)=>write(15,{AccountIndex:42,ApiKeyIndex:3,MarketIndex:1,Index:id,ExpiredAt:1,Sig:'placeholder'},nonce);
// Rust proves every ordinary placement by client index before reporting it (AGT-45).
const proven=(command,count,status='open')=>http('GET',`/api/v1/accountOrders?account_index=42&client_order_indexes=${Array.from({length:count},(_,i)=>`<created:${command}:${i}>`).join(',')}`,{code:200,orders:Array.from({length:count},(_,i)=>({client_order_index:`<created:${command}:${i}>`,status,filled_base_amount:'0'}))},undefined,{afterCommand:command,impl:'rust'});
const only=(impl)=>{records.at(-1).impl=impl;};
const setting=(fraction,mode,nonce)=>write(20,{AccountIndex:42,ApiKeyIndex:3,MarketIndex:1,InitialMarginFraction:fraction,MarginMode:mode,ExpiredAt:1,Sig:'placeholder'},nonce);
ws(0,{type:'update/market_stats',channel:'market_stats:all',market_stats:Object.fromEntries(stats.map(s=>[s.market_id,s]))});
ws(1,{type:'subscribed/account_all',channel:'account_all:42'});
ws(1,{type:'subscribed/account_all_orders',channel:'account_all_orders:42'});
ws(1,{type:'update/account_all_orders',channel:'account_all_orders:42',orders:{1:[row(7001)]}});
command({op:'cancelOrders',ids:['7001']}); cancel(7001,7);
// Rust reports a cancel only once Lighter's rows show how the order ended (TEAL-1303).
http('GET','/api/v1/accountOrders?account_index=42&client_order_indexes=7001',{code:200,orders:[row(7001,{status:'canceled'})]},undefined,{afterCommand:1,impl:'rust'});
open([],1);
command({op:'placeOrders',orders:[{symbol:'ETH',type:'limit',side:'buy',price:90,amount:0.25,timeInForce:'PostOnly'}]});write(14,orderInfo(9000,250,0,2),8);proven(2,1);
command({op:'setLeverage',symbol:'ETH',leverage:5});setting(2000,0,9);http('GET','/api/v1/account?by=index&value=42',account(5,0),undefined,{afterCommand:3});
command({op:'setMarginType',symbol:'ETH',isolated:true});setting(2000,1,10);http('GET','/api/v1/account?by=index&value=42',account(5,1),undefined,{afterCommand:4});
command({op:'setPositionMode',hedged:false});
command({op:'placeOrders',orders:[{symbol:'ETH',type:'limit',side:'buy',price:90,amount:0.25,stopLoss:80,takeProfit:120}]});
// One create_grouped_orders (OTOCO): parent, then reduce-only IOC stop-loss and take-profit legs.
const leg=({AccountIndex,ApiKeyIndex,Nonce,Sig,ExpiredAt,L2TxAttributes,...order})=>order;
const {L2TxAttributes}=orderInfo(0,0);
write(28,{AccountIndex:42,ApiKeyIndex:3,GroupingType:3,Orders:[leg(orderInfo(9000,250)),leg(orderInfo(7920,0,2,0,1,1,8000)),leg(orderInfo(11880,0,4,0,1,1,12000))],ExpiredAt:1,Sig:'placeholder',...(L2TxAttributes?{L2TxAttributes}:{})},11);records.at(-1).afterCommand=6;
// The stream proves every leg by the client index this replay minted.
const legs=[row(7002,{client_order_index:'<created:6:0>'}),row(7003,{client_order_index:'<created:6:1>',type:'stop-loss',is_ask:true,reduce_only:true,time_in_force:0,initial_base_amount:'0',remaining_base_amount:'0',price:'79.2',trigger_price:'80'}),row(7004,{client_order_index:'<created:6:2>',type:'take-profit',is_ask:true,reduce_only:true,time_in_force:0,initial_base_amount:'0',remaining_base_amount:'0',price:'118.8',trigger_price:'120'})];
// Pushed once the grouped write is served, before its acknowledgement is consumed.
ws(1,{type:'update/account_all_orders',channel:'account_all_orders:42',orders:{1:legs}});Object.assign(records.at(-1),{beforeAck:true,afterCommand:6});
// The ordinary account update follows the command, as for any placement.
ws(1,{type:'update/account_all_orders',channel:'account_all_orders:42',orders:{1:legs}});open(legs.map((r)=>({...r,client_order_index:Number(r.order_index)})),6);
command({op:'amendOrder',id:'7002',price:95,amount:0.5});
// TS cancels and replaces; Rust edits the resting limit in place with ModifyOrder (tx 17).
cancel(7002,12);only('ts');write(14,orderInfo(9500,500),13);only('ts');open(legs.slice(1).map((r)=>({...r,client_order_index:Number(r.order_index)})),7);only('ts');
write(17,{AccountIndex:42,ApiKeyIndex:3,MarketIndex:1,Index:7002,BaseAmount:500,Price:9500,TriggerPrice:0,ExpiredAt:1,Sig:'placeholder'},12);only('rust');
// Rust completes the modify only once its tx has executed (AGT-77; status 2).
http('GET','/api/v1/tx?by=hash&value=offline-tx-12',{code:200,hash:'offline-tx-12',status:2,event_info:JSON.stringify({ae:''})},undefined,{afterCommand:7,impl:'rust'});
open([{...legs[0],price:'95',initial_base_amount:'0.5',remaining_base_amount:'0.5'},...legs.slice(1)].map((r)=>({...r,client_order_index:Number(r.order_index)})),7);only('rust');
command({op:'placeOrders',orders:[{symbol:'ETH',type:'limit',side:'buy',price:96,amount:0.25},{symbol:'ETH',type:'limit',side:'buy',price:97,amount:0.5}]});
// The modify spends one nonce where TS spent two, so Rust's batch starts one lower.
const batch=(nonce,impl)=>{http('POST','/api/v1/sendTxBatch',{code:200,tx_hash:['offline-tx-'+nonce,'offline-tx-'+(nonce+1)]},new URLSearchParams({tx_types:'[14,14]',tx_infos:JSON.stringify([JSON.stringify({...orderInfo(9600,250),Nonce:nonce}),JSON.stringify({...orderInfo(9700,500),Nonce:nonce+1})])}).toString());only(impl);};
batch(14,'ts');batch(13,'rust');proven(8,2);
// The legacy array payload makes TS emit both a FILLED order and the execution.
// Rust accepts the execution once; the independent gate oracle removes the TS duplicate.
const filled=row(8001,{status:'filled',price:'100',initial_base_amount:'0.25',filled_base_amount:'0.25',remaining_base_amount:'0',updated_at:EPOCH+6500});
ws(1,{type:'update/account_all',channel:'account_all:42',data:{orders:[filled],fills:[{fillId:'execution-1',orderId:'8001',symbol:'ETH',side:'BUY',price:'100',size:'0.25',timestamp:EPOCH+6500}]}},6500);
mkdirSync(dirname(out),{recursive:true});writeFileSync(out,records.map(r=>JSON.stringify(r)).join('\n')+'\n');
console.log(JSON.stringify({out,events:records.filter(r=>['ws','command'].includes(r.type)).length,commands:records.filter(r=>r.type==='command').length}));
