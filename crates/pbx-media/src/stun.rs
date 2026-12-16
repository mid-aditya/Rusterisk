use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

pub fn is_stun_packet(packet: &[u8]) -> bool {
    packet.len() >= 20 && packet[4..8] == MAGIC_COOKIE.to_be_bytes()
}

pub(crate) fn build_message(
    message_type: u16,
    transaction_id: [u8; 12],
    attrs: &[(u16, Vec<u8>)],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + attrs.len() * 12);
    out.extend_from_slice(&message_type.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
    out.extend_from_slice(&transaction_id);
    let attrs_start = out.len();
    for (attr_type, value) in attrs {
        out.extend_from_slice(&attr_type.to_be_bytes());
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value);
        while (out.len() - attrs_start) % 4 != 0 {
            out.push(0);
        }
    }
    let length = (out.len() - attrs_start) as u16;
    out[2..4].copy_from_slice(&length.to_be_bytes());
    out
}

pub(crate) type ParsedMessage = (u16, [u8; 12], Vec<(u16, Vec<u8>)>);

pub(crate) fn parse_message(packet: &[u8]) -> Option<ParsedMessage> {
    if !is_stun_packet(packet) {
        return None;
    }
    let message_type = u16::from_be_bytes([packet[0], packet[1]]);
    let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if packet.len() < 20 + total_len {
        return None;
    }
    let transaction_id: [u8; 12] = packet[8..20].try_into().ok()?;
    let mut attrs = Vec::new();
    let mut offset = 20;
    let end = 20 + total_len;
    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            return None;
        }
        attrs.push((attr_type, packet[offset..offset + attr_len].to_vec()));
        offset += attr_len + ((4 - (attr_len % 4)) % 4);
    }
    Some((message_type, transaction_id, attrs))
}

pub(crate) fn xor_address_value(addr: SocketAddr, transaction_id: &[u8; 12]) -> Vec<u8> {
    let mut value = Vec::with_capacity(20);
    value.push(0);
    match addr.ip() {
        IpAddr::V4(ip) => {
            value.push(0x01);
            let port = addr.port() ^ ((MAGIC_COOKIE >> 16) as u16);
            value.extend_from_slice(&port.to_be_bytes());
            let xored = u32::from(ip) ^ MAGIC_COOKIE;
            value.extend_from_slice(&xored.to_be_bytes());
        }
        IpAddr::V6(ip) => {
            value.push(0x02);
            let port = addr.port() ^ ((MAGIC_COOKIE >> 16) as u16);
            value.extend_from_slice(&port.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(transaction_id);
            let octets = ip.octets();
            for index in 0..16 {
                value.push(octets[index] ^ mask[index]);
            }
        }
    }
    value
}

pub(crate) fn decode_xor_address(value: &[u8], transaction_id: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 4 {
        return None;
    }
    let family = value[1];
    let port = u16::from_be_bytes([value[2], value[3]]) ^ ((MAGIC_COOKIE >> 16) as u16);
    match family {
        0x01 if value.len() >= 8 => {
            let xored = u32::from_be_bytes([value[4], value[5], value[6], value[7]]);
            let ip = Ipv4Addr::from(xored ^ MAGIC_COOKIE);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if value.len() >= 20 => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(transaction_id);
            let mut octets = [0u8; 16];
            for index in 0..16 {
                octets[index] = value[4 + index] ^ mask[index];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

pub fn binding_request(transaction_id: [u8; 12]) -> Vec<u8> {
    build_message(BINDING_REQUEST, transaction_id, &[])
}

pub fn binding_response(request: &[u8], mapped: SocketAddr) -> Option<Vec<u8>> {
    let (message_type, transaction_id, _) = parse_message(request)?;
    if message_type != BINDING_REQUEST {
        return None;
    }
    let value = xor_address_value(mapped, &transaction_id);
    Some(build_message(
        BINDING_RESPONSE,
        transaction_id,
        &[(ATTR_XOR_MAPPED_ADDRESS, value)],
    ))
}

pub fn mapped_address(response: &[u8]) -> Option<SocketAddr> {
    let (message_type, transaction_id, attrs) = parse_message(response)?;
    if message_type != BINDING_RESPONSE {
        return None;
    }
    attrs
        .iter()
        .find(|(attr_type, _)| *attr_type == ATTR_XOR_MAPPED_ADDRESS)
        .and_then(|(_, value)| decode_xor_address(value, &transaction_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_request_and_response_roundtrip() {
        let transaction_id = [0x11; 12];
        let request = binding_request(transaction_id);
        assert!(is_stun_packet(&request));
        let mapped = SocketAddr::from(([198, 51, 100, 7], 40000));
        let response = binding_response(&request, mapped).expect("binding response");
        assert!(is_stun_packet(&response));
        assert_eq!(&response[8..20], &transaction_id);
        assert_eq!(mapped_address(&response), Some(mapped));
    }

    #[test]
    fn xor_address_roundtrips_ipv4_and_ipv6() {
        let transaction_id = [0x22; 12];
        for addr in [
            SocketAddr::from(([203, 0, 113, 9], 51234)),
            "[2001:db8::42]:3478".parse().unwrap(),
        ] {
            let value = xor_address_value(addr, &transaction_id);
            assert_eq!(decode_xor_address(&value, &transaction_id), Some(addr));
        }
        assert!(binding_response(b"not stun", SocketAddr::from(([127, 0, 0, 1], 3478))).is_none());
        assert!(mapped_address(b"not stun").is_none());
    }
}
