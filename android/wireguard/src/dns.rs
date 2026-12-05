use crate::DnsResolver;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::Semaphore,
    time::{Instant, timeout_at},
};

const DNS_HEADER: usize = 12;
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_UDP_LIMIT: usize = 512;

#[derive(Clone)]
pub struct Dns {
    resolve: DnsResolver,
    slots: Arc<Semaphore>,
}

impl Dns {
    pub fn new(resolve: DnsResolver) -> Self {
        Self {
            resolve,
            slots: Arc::new(Semaphore::new(4)),
        }
    }

    pub async fn answer(&self, request: Vec<u8>, udp_limit: Option<usize>) -> Option<Vec<u8>> {
        let (question_end, advertised_size) = query_details(&request)?;
        let maximum = udp_limit.map_or(u16::MAX as usize, |limit| limit.min(advertised_size));
        let deadline = Instant::now() + DNS_TIMEOUT;
        if let Ok(Ok(permit)) = timeout_at(deadline, self.slots.clone().acquire_owned()).await {
            let resolve = self.resolve.clone();
            let original = request.clone();
            let task = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                resolve(&original)
            });
            if let Ok(Ok(Some(answer))) = timeout_at(deadline, task).await
                && answer.len() >= DNS_HEADER
                && answer[..2] == request[..2]
                && answer[2] & 0x80 != 0
            {
                if answer.len() <= maximum {
                    return Some(answer);
                }
                return Some(short_reply(&request, question_end, maximum, 0x02, 0));
            }
        }
        Some(short_reply(&request, question_end, maximum, 0, 2))
    }

    pub async fn serve_tcp(self, mut stream: DuplexStream) -> io::Result<()> {
        loop {
            let length = match stream.read_u16().await {
                Ok(length) => usize::from(length),
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            };
            if length < DNS_HEADER {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut request = vec![0; length];
            stream.read_exact(&mut request).await?;
            let response = self
                .answer(request, None)
                .await
                .ok_or(io::ErrorKind::InvalidData)?;
            stream.write_u16(response.len() as u16).await?;
            stream.write_all(&response).await?;
        }
    }
}

fn query_details(request: &[u8]) -> Option<(usize, usize)> {
    if request.len() < DNS_HEADER || request[2] & 0x80 != 0 || request[4..6] != [0, 1] {
        return None;
    }
    let question_end = skip_name(request, DNS_HEADER)?.checked_add(4)?;
    request.get(..question_end)?;
    if request[6..10] != [0; 4] {
        return None;
    }

    let mut limit = DEFAULT_UDP_LIMIT;
    let mut offset = question_end;
    let additional = u16::from_be_bytes([request[10], request[11]]);
    for _ in 0..additional {
        offset = skip_name(request, offset)?;
        let fields = request.get(offset..offset.checked_add(10)?)?;
        let length = usize::from(u16::from_be_bytes([fields[8], fields[9]]));
        if fields[..2] == [0, 41] {
            limit = usize::from(u16::from_be_bytes([fields[2], fields[3]])).max(DEFAULT_UDP_LIMIT);
        }
        offset += fields.len() + length;
        request.get(..offset)?;
    }
    (offset == request.len()).then_some((question_end, limit))
}

fn skip_name(packet: &[u8], mut offset: usize) -> Option<usize> {
    loop {
        let label = *packet.get(offset)?;
        offset += 1;
        match label {
            0 => return Some(offset),
            1..=63 => offset += usize::from(label),
            192..=255 => {
                packet.get(offset)?;
                return Some(offset + 1);
            }
            _ => return None,
        }
    }
}

fn short_reply(query: &[u8], question_end: usize, maximum: usize, flag: u8, rcode: u8) -> Vec<u8> {
    let mut reply = query[..if question_end <= maximum {
        question_end
    } else {
        DNS_HEADER
    }]
        .to_vec();
    reply[2] = (query[2] & 0x79) | 0x80 | flag;
    reply[3] = 0x80 | (query[3] & 0x10) | rcode;
    reply[4..DNS_HEADER].fill(0);
    reply[5] = u8::from(question_end <= maximum);
    reply
}
