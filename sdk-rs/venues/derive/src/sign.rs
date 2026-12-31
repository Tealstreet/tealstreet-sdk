//! Derive v3 action signing: the fixed `Matching` EIP-712 domain, the `Action`
//! envelope and TRADE_MODULE order data. Decimals are exact e18 integers whose wire
//! spelling is formatted from the signed word, so the two can never disagree.
use safe_cex_crypto::{eip712, ethereum};

/// The v2 mainnet Matching contract; Derive keeps it as the domain on every network.
pub const MATCHING: [u8; 20] = address_bytes("eB8d770ec18DB98Db922E9D83260A585b9F0DeAD");
pub const TRADE_MODULE: [u8; 20] = address_bytes("B8D20c2B7a1Ad2EE33Bc50eF10876eD3035b5e7b");

const ACTION_TYPE: &[u8] = b"Action(uint256 subaccountId,uint256 nonce,address module,bytes data,uint256 expiry,address owner,address signer)";
const DOMAIN_TYPE: &[u8] =
    b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
const E18_SCALE: u32 = 18;
/// Derive rejects, rather than truncates, e18 words that are not multiples of 1e6.
const MAX_FRACTION_DIGITS: i64 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub const fn chain_id(self) -> u64 {
        match self {
            Self::Mainnet => 1,
            Self::Testnet => 11_155_111,
        }
    }

    pub fn domain_separator(self) -> [u8; 32] {
        let mut encoded = [0u8; 160];
        encoded[..32].copy_from_slice(&ethereum::keccak256(DOMAIN_TYPE));
        encoded[32..64].copy_from_slice(&ethereum::keccak256(b"Matching"));
        encoded[64..96].copy_from_slice(&ethereum::keccak256(b"1.0"));
        encoded[96..128].copy_from_slice(&u64_word(self.chain_id()));
        encoded[128..].copy_from_slice(&address_word(MATCHING));
        ethereum::keccak256(&encoded)
    }
}

pub fn action_typehash() -> [u8; 32] {
    ethereum::keccak256(ACTION_TYPE)
}

/// A non-negative decimal scaled by 1e18 with at most twelve fractional digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct E18(u128);

impl E18 {
    /// Exact parse of a plain or scientific decimal, as f64 formatting may produce.
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || format!("Invalid Derive decimal {value:?}");
        let (mantissa, exponent) = match value.find(['e', 'E']) {
            Some(index) => (
                &value[..index],
                value[index + 1..].parse::<i32>().map_err(|_| invalid())?,
            ),
            None => (value, 0),
        };
        let mut digits = Vec::with_capacity(mantissa.len());
        let mut fraction_digits = None;
        for byte in mantissa.bytes() {
            match byte {
                b'.' if fraction_digits.is_none() => fraction_digits = Some(0i64),
                b'0'..=b'9' => {
                    digits.push(byte - b'0');
                    if let Some(count) = fraction_digits.as_mut() {
                        *count += 1;
                    }
                }
                _ => return Err(invalid()),
            }
        }
        if digits.is_empty() {
            return Err(invalid());
        }
        let mut fraction = fraction_digits.unwrap_or(0) - i64::from(exponent);
        while fraction > 0 && digits.last() == Some(&0) {
            digits.pop();
            fraction -= 1;
        }
        if digits.iter().all(|digit| *digit == 0) {
            return Ok(Self(0));
        }
        if fraction > MAX_FRACTION_DIGITS {
            return Err(format!(
                "Derive decimal {value:?} exceeds {MAX_FRACTION_DIGITS} fractional digits"
            ));
        }
        let overflow = || format!("Derive decimal {value:?} exceeds the e18 range");
        let shift = u32::try_from(i64::from(E18_SCALE) - fraction).map_err(|_| overflow())?;
        let mut scaled = 0u128;
        for digit in digits {
            scaled = scaled
                .checked_mul(10)
                .and_then(|value| value.checked_add(u128::from(digit)))
                .ok_or_else(overflow)?;
        }
        10u128
            .checked_pow(shift)
            .and_then(|factor| scaled.checked_mul(factor))
            .map(Self)
            .ok_or_else(overflow)
    }

    pub const fn raw(self) -> u128 {
        self.0
    }

    /// Canonical decimal spelling of the signed word: no exponent, no trailing zeros.
    pub fn wire(self) -> String {
        let scale = 10u128.pow(E18_SCALE);
        let (integer, fraction) = (self.0 / scale, self.0 % scale);
        if fraction == 0 {
            return integer.to_string();
        }
        let fraction = format!("{fraction:018}");
        format!("{integer}.{}", fraction.trim_end_matches('0'))
    }

    fn word(self) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[16..].copy_from_slice(&self.0.to_be_bytes());
        word
    }
}

/// TRADE_MODULE order data. Direction is `is_bid`; `amount` is always positive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeData {
    /// The instrument's `base_asset_address`, not its ERC-20.
    pub asset: [u8; 20],
    /// The instrument's `base_asset_sub_id`; zero for perps.
    pub sub_id: [u8; 32],
    pub limit_price: E18,
    pub amount: E18,
    /// Per-unit USDC fee cap.
    pub max_fee: E18,
    pub recipient_id: u64,
    pub is_bid: bool,
}

impl TradeData {
    /// `abi.encode(address,uint256,int256,int256,uint256,uint256,bool)`: seven static
    /// words. Positive e18 values below 2^128 are already valid two's-complement int256.
    pub fn encode(&self) -> Result<[u8; 224], String> {
        if self.amount.raw() == 0 || self.limit_price.raw() == 0 {
            return Err("Derive orders require a positive amount and limit price".into());
        }
        let mut encoded = [0u8; 224];
        encoded[..32].copy_from_slice(&address_word(self.asset));
        encoded[32..64].copy_from_slice(&self.sub_id);
        encoded[64..96].copy_from_slice(&self.limit_price.word());
        encoded[96..128].copy_from_slice(&self.amount.word());
        encoded[128..160].copy_from_slice(&self.max_fee.word());
        encoded[160..192].copy_from_slice(&u64_word(self.recipient_id));
        encoded[192..].copy_from_slice(&u64_word(u64::from(self.is_bid)));
        Ok(encoded)
    }
}

/// The signed envelope shared by every Derive module action.
#[derive(Clone, Copy, Debug)]
pub struct Action<'a> {
    pub subaccount_id: u64,
    /// UTC nanoseconds, sent as a decimal string.
    pub nonce: u64,
    pub module: [u8; 20],
    /// The module's ABI-encoded data; EIP-712 signs its keccak.
    pub data: &'a [u8],
    /// `signature_expiry_sec`.
    pub expiry: u64,
    pub owner: [u8; 20],
    pub signer: [u8; 20],
}

impl Action<'_> {
    pub fn hash(&self) -> [u8; 32] {
        let mut encoded = [0u8; 256];
        encoded[..32].copy_from_slice(&action_typehash());
        encoded[32..64].copy_from_slice(&u64_word(self.subaccount_id));
        encoded[64..96].copy_from_slice(&u64_word(self.nonce));
        encoded[96..128].copy_from_slice(&address_word(self.module));
        encoded[128..160].copy_from_slice(&ethereum::keccak256(self.data));
        encoded[160..192].copy_from_slice(&u64_word(self.expiry));
        encoded[192..224].copy_from_slice(&address_word(self.owner));
        encoded[224..].copy_from_slice(&address_word(self.signer));
        ethereum::keccak256(&encoded)
    }

    pub fn digest(&self, network: Network) -> [u8; 32] {
        eip712::hash_prehashed(network.domain_separator(), self.hash())
    }
}

/// `public/login` and REST header auth: EIP-191 over the decimal millisecond timestamp.
pub fn login_digest(timestamp_ms: u64) -> [u8; 32] {
    ethereum::ethereum_message_hash(timestamp_ms.to_string().as_bytes())
}

/// `0x` + r || s || v with v = 27/28, the spelling Derive verifies.
pub fn sign_digest(digest: &[u8; 32], private_key: &str) -> Result<String, String> {
    let signature = ethereum::sign_digest(digest, private_key)?;
    let raw = signature.strip_prefix("0x").unwrap_or(&signature);
    if raw.len() != 130 || !matches!(&raw[128..], "1b" | "1c") {
        return Err("Invalid Derive Ethereum signature shape".into());
    }
    Ok(format!("0x{raw}"))
}

/// Strict `0x` + 40 hex; mixed case must satisfy EIP-55.
pub fn parse_address(value: &str) -> Result<[u8; 20], String> {
    let invalid = || format!("Invalid Derive address {value:?}");
    let body = value.strip_prefix("0x").ok_or_else(invalid)?;
    if body.len() != 40 || !body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    ethereum::get_address(value).map_err(|_| invalid())?;
    Ok(address_bytes(body))
}

/// Decimal uint256, as Derive spells `base_asset_sub_id`.
pub fn parse_uint256(value: &str) -> Result<[u8; 32], String> {
    let invalid = || format!("Invalid Derive uint256 {value:?}");
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let mut word = [0u8; 32];
    for digit in value.bytes() {
        let mut carry = u16::from(digit - b'0');
        for byte in word.iter_mut().rev() {
            let product = u16::from(*byte) * 10 + carry;
            *byte = product as u8;
            carry = product >> 8;
        }
        if carry != 0 {
            return Err(invalid());
        }
    }
    Ok(word)
}

const fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => panic!("validated hexadecimal digit"),
    }
}

const fn address_bytes(body: &str) -> [u8; 20] {
    let body = body.as_bytes();
    let mut address = [0u8; 20];
    let mut index = 0;
    while index < 20 {
        address[index] = (hex_digit(body[index * 2]) << 4) | hex_digit(body[index * 2 + 1]);
        index += 1;
    }
    address
}

fn u64_word(value: u64) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

fn address_word(address: [u8; 20]) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(&address);
    word
}
