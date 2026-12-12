//! Stateless Flux P2P payload encoders and decoders.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use fluxd_consensus::constants::PROTOCOL_VERSION;
use fluxd_primitives::block::{BlockHeader, CompactBlockHeader};
use fluxd_primitives::compact_block::{BlockTransactions, BlockTransactionsRequest, CompactBlock};
use fluxd_primitives::encoding::{Decoder, Encoder};

pub const MAX_PAYLOAD_SIZE: usize = 4 * 1024 * 1024;
pub const MAX_HEADERS_RESULTS: usize = 160;
pub const MAX_CMPHEADERS_RESULTS: usize = 2000;
pub const MAX_ADDR_RESULTS: usize = 1000;
pub const MAX_INV_RESULTS: usize = 50_000;
pub const NODE_NETWORK: u64 = 1;
/// BIP 157 compact block filter serving bit (1 << 6).
pub const NODE_COMPACT_FILTERS: u64 = 1 << 6;
pub const NODE_NETWORK_LIMITED: u64 = 1 << 10;
/// BIP 157 basic filter type (`0x00`).
pub const BIP157_FILTER_TYPE_BASIC: u8 = 0x00;
/// Maximum number of filters per BIP 157 `getcfilters` request.
pub const BIP157_MAX_CFILTERS_RANGE: u32 = 1_000;
/// Maximum number of filter headers per BIP 157 `getcfheaders` request.
pub const BIP157_MAX_CFHEADERS_RANGE: u32 = 2_000;
/// Block height stride between BIP 157 `cfcheckpt` filter header checkpoints.
pub const BIP157_CFCHECKPT_INTERVAL: u32 = 1_000;
pub const MAX_CFCHECKPT_HEADERS: usize = 100_000;
pub const MSG_TX: u32 = 1;
pub const MSG_BLOCK: u32 = 2;
/// Flux v9.1.0 BIP 152 compact block inv type (11; type 4 is MSG_SPORK on Flux).
pub const MSG_CMPCT_BLOCK: u32 = 11;

/// BIP 157 `getcfilters` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFilters {
    pub filter_type: u8,
    pub start_height: u32,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfilter` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFilter {
    pub filter_type: u8,
    pub block_hash: fluxd_consensus::Hash256,
    pub filter: Vec<u8>,
}

/// BIP 157 `getcfheaders` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFHeaders {
    pub filter_type: u8,
    pub start_height: u32,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfheaders` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFHeaders {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
    pub prev_filter_header: fluxd_consensus::Hash256,
    pub filter_hashes: Vec<fluxd_consensus::Hash256>,
}

/// BIP 157 `getcfcheckpt` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFCheckpt {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfcheckpt` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFCheckpt {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
    pub filter_headers: Vec<fluxd_consensus::Hash256>,
}

pub fn build_getcfilters_payload(msg: &GetCFilters) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(37);
    encoder.write_u8(msg.filter_type);
    encoder.write_u32_le(msg.start_height);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfilters(payload: &[u8]) -> Result<GetCFilters, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let start_height = decoder.read_u32_le().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfilters payload".to_string());
    }
    Ok(GetCFilters {
        filter_type,
        start_height,
        stop_hash,
    })
}

pub fn build_cfilter_payload(msg: &CFilter) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(38 + msg.filter.len());
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.block_hash);
    encoder.write_varint(msg.filter.len() as u64);
    encoder.write_bytes(&msg.filter);
    encoder.into_inner()
}

pub fn parse_cfilter(payload: &[u8]) -> Result<CFilter, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let block_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let filter_len = decoder.read_varint().map_err(|err| err.to_string())?;
    let filter_len =
        usize::try_from(filter_len).map_err(|_| "cfilter length overflow".to_string())?;
    if filter_len > MAX_PAYLOAD_SIZE {
        return Err("cfilter payload too large".to_string());
    }
    let filter = decoder
        .read_bytes(filter_len)
        .map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in cfilter payload".to_string());
    }
    Ok(CFilter {
        filter_type,
        block_hash,
        filter,
    })
}

pub fn build_getcfheaders_payload(msg: &GetCFHeaders) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(37);
    encoder.write_u8(msg.filter_type);
    encoder.write_u32_le(msg.start_height);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfheaders(payload: &[u8]) -> Result<GetCFHeaders, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let start_height = decoder.read_u32_le().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfheaders payload".to_string());
    }
    Ok(GetCFHeaders {
        filter_type,
        start_height,
        stop_hash,
    })
}

pub fn build_cfheaders_payload(msg: &CFHeaders) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(74 + msg.filter_hashes.len().saturating_mul(32));
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.write_hash_le(&msg.prev_filter_header);
    encoder.write_varint(msg.filter_hashes.len() as u64);
    for hash in &msg.filter_hashes {
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}

pub fn parse_cfheaders(payload: &[u8]) -> Result<CFHeaders, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let prev_filter_header = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cfheaders count overflow".to_string())?;
    if count > BIP157_MAX_CFHEADERS_RANGE as usize {
        return Err("cfheaders count exceeds BIP 157 limit".to_string());
    }
    let mut filter_hashes = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        filter_hashes.push(decoder.read_hash_le().map_err(|err| err.to_string())?);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cfheaders payload".to_string());
    }
    Ok(CFHeaders {
        filter_type,
        stop_hash,
        prev_filter_header,
        filter_hashes,
    })
}

pub fn build_getcfcheckpt_payload(msg: &GetCFCheckpt) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(33);
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfcheckpt(payload: &[u8]) -> Result<GetCFCheckpt, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfcheckpt payload".to_string());
    }
    Ok(GetCFCheckpt {
        filter_type,
        stop_hash,
    })
}

pub fn build_cfcheckpt_payload(msg: &CFCheckpt) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(42 + msg.filter_headers.len().saturating_mul(32));
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.write_varint(msg.filter_headers.len() as u64);
    for header in &msg.filter_headers {
        encoder.write_hash_le(header);
    }
    encoder.into_inner()
}

pub fn parse_cfcheckpt(payload: &[u8]) -> Result<CFCheckpt, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cfcheckpt count overflow".to_string())?;
    if count > MAX_CFCHECKPT_HEADERS {
        return Err("cfcheckpt count too large".to_string());
    }
    let mut filter_headers = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        filter_headers.push(decoder.read_hash_le().map_err(|err| err.to_string())?);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cfcheckpt payload".to_string());
    }
    Ok(CFCheckpt {
        filter_type,
        stop_hash,
        filter_headers,
    })
}

pub fn build_sendcmpct_payload(high_bandwidth: bool, version: u64) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_u8(u8::from(high_bandwidth));
    encoder.write_u64_le(version);
    encoder.into_inner()
}

pub fn parse_sendcmpct(payload: &[u8]) -> Result<(bool, u64), String> {
    let mut decoder = Decoder::new(payload);
    let flag = decoder.read_u8().map_err(|err| err.to_string())? != 0;
    let version = decoder.read_u64_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in sendcmpct payload".to_string());
    }
    Ok((flag, version))
}

pub fn parse_cmpheaders(payload: &[u8]) -> Result<Vec<CompactBlockHeader>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cmpheaders count too large".to_string())?;
    if count > MAX_CMPHEADERS_RESULTS {
        return Err("cmpheaders count too large".to_string());
    }
    let mut headers = Vec::with_capacity(decoder.bounded_capacity(count, 108));
    for _ in 0..count {
        let header = CompactBlockHeader::consensus_decode_from(&mut decoder)
            .map_err(|err| err.to_string())?;
        headers.push(header);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cmpheaders payload".to_string());
    }
    Ok(headers)
}

pub fn build_cmpheaders_payload(headers: &[CompactBlockHeader]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(headers.len() as u64);
    for header in headers {
        header.consensus_encode_into(&mut encoder);
    }
    encoder.into_inner()
}

pub fn build_cmpctblock_payload(block: &CompactBlock) -> Result<Vec<u8>, String> {
    block.consensus_encode().map_err(|err| err.to_string())
}

pub fn parse_cmpctblock(payload: &[u8]) -> Result<CompactBlock, String> {
    CompactBlock::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn build_getblocktxn_payload(req: &BlockTransactionsRequest) -> Vec<u8> {
    req.consensus_encode()
}

pub fn parse_getblocktxn(payload: &[u8]) -> Result<BlockTransactionsRequest, String> {
    BlockTransactionsRequest::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn build_blocktxn_payload(resp: &BlockTransactions) -> Result<Vec<u8>, String> {
    resp.consensus_encode().map_err(|err| err.to_string())
}

pub fn parse_blocktxn(payload: &[u8]) -> Result<BlockTransactions, String> {
    BlockTransactions::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn parse_pong_nonce(payload: &[u8]) -> Option<u64> {
    if payload.len() < 8 {
        return None;
    }
    let bytes: [u8; 8] = payload[..8].try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

pub fn parse_headers(payload: &[u8]) -> Result<Vec<BlockHeader>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "header count too large".to_string())?;
    if count > MAX_HEADERS_RESULTS {
        return Err("header count too large".to_string());
    }
    let mut headers = Vec::with_capacity(decoder.bounded_capacity(count, 141));
    for _ in 0..count {
        let header = BlockHeader::consensus_decode_from(&mut decoder, true)
            .map_err(|err| err.to_string())?;
        let _tx_count = decoder.read_varint().map_err(|err| err.to_string())?;
        headers.push(header);
    }
    Ok(headers)
}

#[derive(Clone, Debug)]
pub struct GetHeadersRequest {
    pub locator: Vec<fluxd_consensus::Hash256>,
    pub stop: fluxd_consensus::Hash256,
}

pub fn parse_getheaders(payload: &[u8]) -> Result<GetHeadersRequest, String> {
    let mut decoder = Decoder::new(payload);
    let _protocol_version = decoder.read_i32_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "locator count too large".to_string())?;
    if count > 128 {
        return Err("locator count too large".to_string());
    }
    let mut locator = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        let hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
        locator.push(hash);
    }
    let stop = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getheaders payload".to_string());
    }
    Ok(GetHeadersRequest { locator, stop })
}

pub fn parse_addr(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    parse_addr_with_services(payload)
        .map(|entries| entries.into_iter().map(|(addr, _)| addr).collect())
}

pub fn parse_addr_with_services(payload: &[u8]) -> Result<Vec<(SocketAddr, u64)>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addr count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addr count too large".to_string());
    }
    let mut addrs = Vec::with_capacity(decoder.bounded_capacity(count, 30));
    for _ in 0..count {
        let _time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let services = decoder.read_u64_le().map_err(|err| err.to_string())?;
        let ip_bytes = decoder.read_fixed::<16>().map_err(|err| err.to_string())?;
        let port_bytes = decoder.read_bytes(2).map_err(|err| err.to_string())?;
        let port = u16::from_be_bytes([port_bytes[0], port_bytes[1]]);
        if port == 0 {
            continue;
        }
        let ip6 = Ipv6Addr::from(ip_bytes);
        let ip = if let Some(ip4) = ip6.to_ipv4_mapped() {
            IpAddr::V4(ip4)
        } else {
            IpAddr::V6(ip6)
        };
        if ip.is_unspecified() || ip.is_loopback() {
            continue;
        }
        addrs.push((SocketAddr::new(ip, port), services));
    }
    Ok(addrs)
}

pub fn build_headers_payload(headers: &[Vec<u8>]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(headers.len() as u64);
    for header_bytes in headers {
        encoder.write_bytes(header_bytes);
        encoder.write_varint(0);
    }
    encoder.into_inner()
}

pub fn build_addr_entries_payload(addrs: &[(SocketAddr, u64)], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(addrs.len() as u64);
    for &(addr, services) in addrs {
        encoder.write_u32_le(now);
        encoder.write_u64_le(if services == 0 {
            NODE_NETWORK
        } else {
            services
        });
        let ip_bytes = match addr.ip() {
            IpAddr::V4(ip4) => {
                let mut out = [0u8; 16];
                out[10] = 0xff;
                out[11] = 0xff;
                out[12..16].copy_from_slice(&ip4.octets());
                out
            }
            IpAddr::V6(ip6) => ip6.octets(),
        };
        encoder.write_bytes(&ip_bytes);
        encoder.write_bytes(&addr.port().to_be_bytes());
    }
    encoder.into_inner()
}

/// BIP 155 network IDs.
pub const BIP155_NET_IPV4: u8 = 0x01;
pub const BIP155_NET_IPV6: u8 = 0x02;
pub const BIP155_NET_TORV2: u8 = 0x03;
pub const BIP155_NET_TORV3: u8 = 0x04;
pub const BIP155_NET_I2P: u8 = 0x05;
pub const BIP155_NET_CJDNS: u8 = 0x06;
pub const BIP155_MAX_ADDR_LEN: usize = 512;

/// Decoded BIP 155 Tor v3 (`network_id == 0x04`) peer address entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TorV3AddrV2 {
    pub pubkey: [u8; 32],
    pub port: u16,
    pub services: u64,
    pub time: u32,
}

/// Decoded BIP 155 `addrv2` payload split cleanly between clearnet IPv4/IPv6 peers and Tor v3
/// `.onion` peers so clearnet and onion peer books remain strictly isolated.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedAddrV2 {
    pub clearnet: Vec<SocketAddr>,
    pub clearnet_with_services: Vec<(SocketAddr, u64)>,
    pub tor_v3: Vec<TorV3AddrV2>,
}

/// Parses a BIP 155 `addrv2` message payload, returning both clearnet IPv4/IPv6 `SocketAddr`s
/// (with their advertised service flags) and validated 32-byte Tor v3 (`network_id == 0x04`)
/// entries while skipping unsupported overlay networks (TorV2/I2P/CJDNS) after length validation
/// per spec.
pub fn parse_addrv2_full(payload: &[u8]) -> Result<ParsedAddrV2, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addrv2 count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addrv2 count too large".to_string());
    }
    let cap = decoder.bounded_capacity(count, 10);
    let mut clearnet = Vec::with_capacity(cap);
    let mut clearnet_with_services = Vec::with_capacity(cap);
    let mut tor_v3 = Vec::new();
    for _ in 0..count {
        let time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let services = decoder.read_varint().map_err(|err| err.to_string())?;
        let net_id = decoder.read_u8().map_err(|err| err.to_string())?;
        let addr_len = decoder.read_varint().map_err(|err| err.to_string())?;
        let addr_len =
            usize::try_from(addr_len).map_err(|_| "addrv2 address length overflow".to_string())?;
        if addr_len > BIP155_MAX_ADDR_LEN {
            return Err("addrv2 address length exceeds BIP 155 limit".to_string());
        }
        let addr_bytes = decoder
            .read_bytes(addr_len)
            .map_err(|err| err.to_string())?;
        let port_bytes = decoder.read_bytes(2).map_err(|err| err.to_string())?;
        let port = u16::from_be_bytes([port_bytes[0], port_bytes[1]]);

        // Enforce BIP 155 known network byte lengths.
        let expected_len = match net_id {
            BIP155_NET_IPV4 => Some(4),
            BIP155_NET_IPV6 => Some(16),
            BIP155_NET_TORV2 => Some(10),
            BIP155_NET_TORV3 => Some(32),
            BIP155_NET_I2P => Some(32),
            BIP155_NET_CJDNS => Some(16),
            _ => None,
        };
        if let Some(expected) = expected_len {
            if addr_len != expected {
                return Err(format!(
                    "addrv2 network {net_id} length mismatch: expected {expected}, got {addr_len}"
                ));
            }
        }
        if port == 0 {
            continue;
        }
        match net_id {
            BIP155_NET_IPV4 => {
                let octets: [u8; 4] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid ipv4 length".to_string())?;
                let ip = IpAddr::V4(Ipv4Addr::from(octets));
                if !ip.is_unspecified() && !ip.is_loopback() {
                    let sock = SocketAddr::new(ip, port);
                    clearnet.push(sock);
                    clearnet_with_services.push((sock, services));
                }
            }
            BIP155_NET_IPV6 => {
                let octets: [u8; 16] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid ipv6 length".to_string())?;
                let ip6 = Ipv6Addr::from(octets);
                if ip6.to_ipv4_mapped().is_some() {
                    // BIP 155: IPv4-mapped IPv6 addresses are invalid in addrv2; ignore.
                    continue;
                }
                let ip = IpAddr::V6(ip6);
                if !ip.is_unspecified() && !ip.is_loopback() {
                    let sock = SocketAddr::new(ip, port);
                    clearnet.push(sock);
                    clearnet_with_services.push((sock, services));
                }
            }
            BIP155_NET_TORV3 => {
                let pubkey: [u8; 32] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid torv3 pubkey length".to_string())?;
                if pubkey == [0u8; 32] {
                    continue;
                }
                tor_v3.push(TorV3AddrV2 {
                    pubkey,
                    port,
                    services,
                    time,
                });
            }
            _ => continue,
        }
    }
    Ok(ParsedAddrV2 {
        clearnet,
        clearnet_with_services,
        tor_v3,
    })
}

/// Parses a BIP 155 `addrv2` message payload, returning routable IPv4/IPv6 `SocketAddr`s
/// while validating and skipping non-IP overlay network entries (Tor/I2P/CJDNS) per spec.
pub fn parse_addrv2(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    parse_addrv2_full(payload).map(|parsed| parsed.clearnet)
}

/// Encodes Tor v3 (`network_id == 0x04`) 32-byte Ed25519 pubkey endpoints into a BIP 155
/// `addrv2` payload.
pub fn build_tor_v3_addrv2_payload(
    entries: &[([u8; 32], u16)],
    services: u64,
    now: u32,
) -> Vec<u8> {
    let valid: Vec<&([u8; 32], u16)> = entries
        .iter()
        .filter(|(pk, port)| *port != 0 && *pk != [0u8; 32])
        .take(MAX_ADDR_RESULTS)
        .collect();
    let mut encoder = Encoder::with_capacity(9 + valid.len().saturating_mul(42));
    encoder.write_varint(valid.len() as u64);
    for (pubkey, port) in valid {
        encoder.write_u32_le(now);
        encoder.write_varint(services);
        encoder.write_u8(BIP155_NET_TORV3);
        encoder.write_varint(32);
        encoder.write_bytes(pubkey);
        encoder.write_bytes(&port.to_be_bytes());
    }
    encoder.into_inner()
}

pub fn build_single_tor_v3_addrv2_payload(
    pubkey: &[u8; 32],
    port: u16,
    services: u64,
    now: u32,
) -> Vec<u8> {
    build_tor_v3_addrv2_payload(&[(*pubkey, port)], services, now)
}

/// Encodes IPv4/IPv6 peer addresses into a BIP 155 `addrv2` payload.
pub fn build_addrv2_payload(addrs: &[SocketAddr], now: u32) -> Vec<u8> {
    let entries: Vec<(SocketAddr, u64)> = addrs.iter().map(|&addr| (addr, NODE_NETWORK)).collect();
    build_addrv2_entries_payload(&entries, now)
}

/// Encodes `(SocketAddr, services)` entries into a BIP 155 `addrv2` payload.
pub fn build_addrv2_entries_payload(addrs: &[(SocketAddr, u64)], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(9 + addrs.len().saturating_mul(26));
    encoder.write_varint(addrs.len() as u64);
    for &(addr, services) in addrs {
        encoder.write_u32_le(now);
        encoder.write_varint(if services == 0 {
            NODE_NETWORK
        } else {
            services
        });
        match addr.ip() {
            IpAddr::V4(ip4) => {
                encoder.write_u8(BIP155_NET_IPV4);
                encoder.write_varint(4);
                encoder.write_bytes(&ip4.octets());
            }
            IpAddr::V6(ip6) => {
                encoder.write_u8(BIP155_NET_IPV6);
                encoder.write_varint(16);
                encoder.write_bytes(&ip6.octets());
            }
        }
        encoder.write_bytes(&addr.port().to_be_bytes());
    }
    encoder.into_inner()
}

pub fn build_single_addr_payload(ip: IpAddr, port: u16, services: u64, now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(31);
    encoder.write_varint(1);
    encoder.write_u32_le(now);
    encoder.write_u64_le(services);
    let ip_bytes = match ip {
        IpAddr::V4(ip4) => {
            let mut out = [0u8; 16];
            out[10] = 0xff;
            out[11] = 0xff;
            out[12..16].copy_from_slice(&ip4.octets());
            out
        }
        IpAddr::V6(ip6) => ip6.octets(),
    };
    encoder.write_bytes(&ip_bytes);
    encoder.write_bytes(&port.to_be_bytes());
    encoder.into_inner()
}

pub fn build_single_addrv2_payload(ip: IpAddr, port: u16, services: u64, now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(34);
    encoder.write_varint(1);
    encoder.write_u32_le(now);
    encoder.write_varint(services);
    match ip {
        IpAddr::V4(ip4) => {
            encoder.write_u8(BIP155_NET_IPV4);
            encoder.write_varint(4);
            encoder.write_bytes(&ip4.octets());
        }
        IpAddr::V6(ip6) => {
            if let Some(ip4) = ip6.to_ipv4_mapped() {
                encoder.write_u8(BIP155_NET_IPV4);
                encoder.write_varint(4);
                encoder.write_bytes(&ip4.octets());
            } else {
                encoder.write_u8(BIP155_NET_IPV6);
                encoder.write_varint(16);
                encoder.write_bytes(&ip6.octets());
            }
        }
    }
    encoder.write_bytes(&port.to_be_bytes());
    encoder.into_inner()
}

#[derive(Clone, Copy, Debug)]
pub struct InventoryVector {
    pub inv_type: u32,
    pub hash: fluxd_consensus::Hash256,
}

pub fn parse_inv(payload: &[u8]) -> Result<Vec<InventoryVector>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "inv count too large".to_string())?;
    if count > MAX_INV_RESULTS {
        return Err("inv count too large".to_string());
    }
    let mut out = Vec::with_capacity(decoder.bounded_capacity(count, 36));
    for _ in 0..count {
        let inv_type = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
        out.push(InventoryVector { inv_type, hash });
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in inv payload".to_string());
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct RejectMessage {
    pub message: String,
    pub code: u8,
    pub reason: String,
    pub data: Option<fluxd_consensus::Hash256>,
}

pub fn parse_reject(payload: &[u8]) -> Result<RejectMessage, String> {
    let mut decoder = Decoder::new(payload);
    let message = decoder.read_var_str().map_err(|err| err.to_string())?;
    let code = decoder.read_u8().map_err(|err| err.to_string())?;
    let reason = decoder.read_var_str().map_err(|err| err.to_string())?;
    let data = match decoder.remaining() {
        0 => None,
        32 => Some(decoder.read_hash_le().map_err(|err| err.to_string())?),
        _ => None,
    };
    Ok(RejectMessage {
        message,
        code,
        reason,
        data,
    })
}

pub fn build_inv_payload(hashes: &[fluxd_consensus::Hash256], inv_type: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(hashes.len() as u64);
    for hash in hashes {
        encoder.write_u32_le(inv_type);
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}

pub fn parse_feefilter(payload: &[u8]) -> Result<i64, String> {
    let mut decoder = Decoder::new(payload);
    let raw = decoder.read_u64_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in feefilter payload".to_string());
    }
    let fee = i64::try_from(raw).unwrap_or(i64::MAX);
    Ok(fee.max(0))
}

pub fn build_feefilter_payload(fee_rate_per_kb: i64) -> Vec<u8> {
    let fee_rate_per_kb = fee_rate_per_kb.max(0);
    let mut encoder = Encoder::new();
    encoder.write_i64_le(fee_rate_per_kb);
    encoder.into_inner()
}

pub fn build_getheaders_payload(locator: &[fluxd_consensus::Hash256]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_i32_le(PROTOCOL_VERSION);
    encoder.write_varint(locator.len() as u64);
    for hash in locator {
        encoder.write_hash_le(hash);
    }
    encoder.write_hash_le(&[0u8; 32]);
    encoder.into_inner()
}

pub fn build_getdata_payload(hashes: &[fluxd_consensus::Hash256], inv_type: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(hashes.len() as u64);
    for hash in hashes {
        encoder.write_u32_le(inv_type);
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}
