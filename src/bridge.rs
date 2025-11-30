use alloc::{vec::Vec};
use defmt::{error, info};
use embassy_executor::{Spawner, task};
use embassy_net::dns::DnsSocket;
use embassy_net::udp::{UdpSocket, PacketMetadata};
use embassy_net::{Ipv4Address, Stack, IpEndpoint};
use embassy_time::{Duration, Timer, with_timeout};
use core::fmt::Write;
use reqwless::{client::{HttpClient, HttpResource}, request::RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json_core::heapless::String;

const HEADERS: [(&str, &str); 2] = [
    ("Content-Type", "application/json"),
    ("hue-application-key", env!("HUE_APPLICATION_KEY")),
];

#[derive(Deserialize, Serialize, Clone)]
pub struct On {
    pub on: bool,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct GroupedLight {
    pub id: uuid::Uuid,
    pub on: On,
}

#[derive(Deserialize, Serialize)]
struct HueResponse<T> {
    data: Vec<T>,
}

type Http<'a> = HttpResource<'a, 
    embassy_net::tcp::client::TcpConnection<'a, 1, 4096, 4096>,
>;

type Client = HttpClient<
    'static,
    embassy_net::tcp::client::TcpClient<'static, 1, 4096, 4096>,
    DnsSocket<'static>
>;

pub fn init(
    spawner: &Spawner,
    http_client: &'static mut Client,
    stack: Stack<'static>,
) { 
    spawner.spawn(runner(http_client, stack))
        .expect("Failed to spawn bridge runner");
}

use critical_section::Mutex;
use core::cell::RefCell;
static TURN_ON: Mutex<RefCell<bool>> = Mutex::new(RefCell::new(false));

const MDNS_PORT: u16 = 5353;
const MDNS_ADDR: Ipv4Address = Ipv4Address::new(224, 0, 0, 251);

pub const fn build_mdns_query() -> [u8; 33] {
    const HEADER: [u8; 12] = [
        0x12, 0x34, // ID
        0x00, 0x00, // Flags (Standard Query)
        0x00, 0x01, // QDCOUNT (1 question)
        0x00, 0x00, // ANCOUNT
        0x00, 0x00, // NSCOUNT
        0x00, 0x00, // ARCOUNT
    ];

    // QNAME: _hue._tcp.local
    const QNAME: [u8; 17] = *b"\x04_hue\x04_tcp\x05local\x00";

    const FOOTER: [u8; 4] = [
        0x00, 0x0c, // QTYPE: PTR
        0x00, 0x01, // QCLASS: IN
    ]; 

    let mut query = [0u8; 33];
    let mut offset = 0;
    query[offset..offset + HEADER.len()].copy_from_slice(&HEADER);
    offset += HEADER.len();
    query[offset..offset + QNAME.len()].copy_from_slice(&QNAME);
    offset += QNAME.len();
    query[offset..offset + FOOTER.len()].copy_from_slice(&FOOTER);

    query
}

pub async fn find_bridge_ip(stack: Stack<'static>) -> Option<Ipv4Address> {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx_buffer = [0; 1024];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_buffer = [0; 1024];

    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_buffer,
        &mut tx_meta,
        &mut tx_buffer,
    );

    // Bind to 5353 to receive multicast responses (if supported/configured)
    // or ephemeral to receive unicast responses.
    // Trying ephemeral first as it's safer.
    if let Err(e) = socket.bind(0) {
        error!("Failed to bind UDP socket: {}", e);
        return None;
    }

    let endpoint = IpEndpoint::new(MDNS_ADDR.into(), MDNS_PORT);

    info!("Sending mDNS query...");
    if let Err(e) = socket.send_to(&build_mdns_query(), endpoint).await {
        error!("Failed to send mDNS query: {}", e);
        return None;
    }

    // Wait for response
    let mut buf = [0u8; 1024];
    match with_timeout(Duration::from_secs(1), socket.recv_from(&mut buf)).await {
        Ok(Ok((len, from))) => {
            info!("Received {} bytes from {}", len, from);
            // Let's check if the packet contains "hue".
            let data = &buf[..len];
            // Simple heuristic search
            if data.windows(4).any(|w| w == b"_hue") {
                let embassy_net::IpAddress::Ipv4(addr) = from.endpoint.addr;
                return Some(addr);
            }
        },
        Ok(Err(e)) => {
            error!("Error receiving: {}", e);
        },
        Err(_) => {
            // Timeout for this recv, loop again
        }
    }
    
    None
}


#[task]
async fn runner(client: &'static mut Client, stack: Stack<'static>) {
    loop {
        let bridge_ip = loop {
            if let Some(ip) = find_bridge_ip(stack).await {
                info!("Found Hue Bridge at {}", ip);
                break ip;
            }
            info!("Hue Bridge not found, retrying...");
            Timer::after(Duration::from_secs(5)).await;
        };

        let mut url: String<64> = String::new();
        write!(url, "https://{}", bridge_ip).unwrap();

        let mut http = match client.resource(&url).await {
            Ok(client) => client,
            Err(e) => {
                error!("Hue Bridge connect failed: {}", e);
                Timer::after(Duration::from_secs(2)).await;
                continue;
            }
        };

        let mut bridge_home = match get_light_groups(&mut http).await {
            Ok(groups) => groups[0].clone(),
            Err(e) => {
                error!("Hue Bridge get groups failed: {}", e);
                continue;
            }
        };

        toggle_lights(bridge_home.on.on);

        let mut last_turn_on = bridge_home.on.on;

        loop {
            Timer::after(Duration::from_secs(1)).await;
            let turn_on = critical_section::with(|cs| {
                *TURN_ON.borrow(cs).borrow()
            });

            if turn_on == last_turn_on {
                continue;
            }
            last_turn_on = turn_on;

            match with_timeout(Duration::from_secs(5), fetch_light_group(&mut http, &mut bridge_home)).await {
                Ok(Err(e)) => {
                    error!("Hue Bridge failure: {}", e);
                }
                Err(e) => {
                    error!("Hue Bridge timeout: {}", e);
                    break;
                }
                _ => {}
            }

            if bridge_home.on.on == turn_on {
                continue;
            }
            
            info!("Turning lights {}", if turn_on { "ON" } else { "OFF" });
            if let Err(e) = with_timeout(Duration::from_secs(5), toggle_light_group(&mut http, &mut bridge_home, turn_on)).await {
                error!("Hue Bridge timeout: {}", e);
                break;
            }
        }
    }
}



pub async fn fetch_light_group<>(
    http: &mut Http<'_>,
    group: &mut GroupedLight,
) -> Result<(), reqwless::Error> {
    get_light_group(http, &group.id).await.map(|g| {
        *group = g;
    })?;
    Ok(())
}

pub fn toggle_lights(on: bool) {
    critical_section::with(|cs| {
        *TURN_ON.borrow(cs).borrow_mut() = on;
    });
}

pub async fn get_light_groups(http: &mut Http<'_>) -> Result<Vec<GroupedLight>, reqwless::Error> {
    // Safety: this buffer is only accessed from this async task before await points
    // that yield control back to the executor, so we ensure exclusive access.
    let mut buffer = [0u8; 4096]; 

    let http_req = http
        .get("/clip/v2/resource/grouped_light")
        .headers(&HEADERS);

    let response = http_req.send(&mut buffer).await?;
    
    let (content, _) = serde_json_core::from_slice::<HueResponse<GroupedLight>>(
        response.body().read_to_end().await?
    ).map_err(|_| reqwless::Error::Codec)?;

    Ok(content.data)
}

pub async fn get_light_group(http: &mut Http<'_>, group_id: &uuid::Uuid) -> Result<GroupedLight, reqwless::Error> {
    // Safety: this buffer is only accessed from this async task before await points
    // that yield control back to the executor, so we ensure exclusive access.
    let mut buffer = [0u8; 4096]; 

    let mut url: String<128> = String::new();
    write!(url, "/clip/v2/resource/grouped_light/{}", group_id).unwrap();

    let http_req = http
        .get(&url) 
        .headers(&HEADERS);

    let response = http_req.send(&mut buffer).await?;
    let (content, _) = serde_json_core::from_slice::<HueResponse<GroupedLight>>(
        response.body().read_to_end().await?
    ).map_err(|_| reqwless::Error::Codec)?;

    Ok(content.data.into_iter().next().unwrap())
}

pub async fn toggle_light_group(
    http: &mut Http<'_>,
    group: &mut GroupedLight,
    on: bool,
) -> Result<(), reqwless::Error> {
    group.on.on = on;

    let mut buffer = [0u8; 4096]; 

    #[derive(Serialize)]
    struct Body {
        on: On,
    }
    let body: String<32> = serde_json_core::to_string(&Body { on: On { on } }).unwrap();
    
    let mut url: String<128> = String::new();
    write!(url, "/clip/v2/resource/grouped_light/{}", group.id).unwrap();

    let http_req = http
        .put(&url) 
        .headers(&HEADERS)
        .body(body.as_bytes());
    let response = http_req.send(&mut buffer).await?;
    let _ = response.body().discard().await?;

    Ok(())
}
