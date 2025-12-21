use alloc::vec::Vec;
use core::fmt::{Display, Write};
use core::net::SocketAddrV4;
use defmt::{error, info};
use embassy_executor::{Spawner, task};
use embassy_net::dns::DnsSocket;
use embassy_net::udp::{UdpSocket, PacketMetadata};
use embassy_net::{Ipv4Address, Stack, IpEndpoint};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer, with_timeout};
use reqwless::{client::{HttpClient, HttpResource}, request::RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json_core::heapless::String;

const HEADERS: [(&str, &str); 2] = [
    ("Content-Type", "application/json"),
    ("hue-application-key", env!("HUE_APPLICATION_KEY")),
];

static SIGNAL: Signal<CriticalSectionRawMutex, SignalCommand> = Signal::new();

const MDNS_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Address::new(224, 0, 0, 251), 5353);

#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum SignalCommand {
    ToggleLights(LightState),
    ChangeScene(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum LightState {
    Off,
    On,
}

impl From<bool> for LightState {
    fn from(value: bool) -> Self {
        if value {
            LightState::On
        } else {
            LightState::Off
        }
    }
}

impl From<LightState> for bool {
    fn from(value: LightState) -> Self {
        match value {
            LightState::On => true,
            LightState::Off => false,
        }
    }
}

impl Display for LightState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LightState::On => write!(f, "On"),
            LightState::Off => write!(f, "Off"),
        }
    }
}

#[derive(Deserialize, Serialize, Clone)]
pub struct On {
    pub on: bool,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct GroupedLight {
    pub id: uuid::Uuid,
    pub on: On,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Scene {
    pub id: uuid::Uuid,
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

    if let Err(e) = socket.bind(0) {
        error!("Failed to bind UDP socket: {}", e);
        return None;
    }

    info!("Sending mDNS query...");
    if let Err(e) = socket.send_to(&build_mdns_query(), IpEndpoint::from(MDNS_ADDR)).await {
        error!("Failed to send mDNS query: {}", e);
        return None;
    }

    // Wait for response
    let mut buf = [0u8; 1024];
    match with_timeout(Duration::from_secs(1), socket.recv_from(&mut buf)).await {
        Ok(Ok((len, from))) => {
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

pub fn init(
    spawner: &Spawner,
    http_client: &'static mut Client,
    stack: Stack<'static>,
) { 
    spawner.spawn(runner(http_client, stack))
        .expect("BridgeRunner");
}

#[task]
async fn runner(client: &'static mut Client, stack: Stack<'static>) {
    let mut last_signal = None;
    loop {
        crate::wifi::wait_for_connection(&stack).await;

        let bridge_ip = loop {
            if let Some(ip) = find_bridge_ip(stack).await {
                info!("Found Hue Bridge at {}", ip);
                break ip;
            }
            info!("Hue Bridge not found, retrying...");
            Timer::after_secs(5).await;
        };

        let mut url: String<64> = String::new();
        write!(url, "https://{}/clip/v2", bridge_ip).unwrap();

        let mut http = match client.resource(&url).await {
            Ok(client) => client,
            Err(e) => {
                error!("Hue Bridge connect failed: {}", e);
                Timer::after_secs(5).await;
                continue;
            }
        };

        let mut bridge_home = match get_groups(&mut http).await {
            Ok(groups) => groups[0].clone(),
            Err(e) => {
                error!("Hue Bridge get groups failed: {}", e);
                continue;
            }
        };

        let scenes = match get_scenes(&mut http).await {
            Ok(scenes) => scenes,
            Err(e) => {
                error!("Hue Bridge get scenes failed: {}", e);
                continue;
            }
        };

        last_signal.inspect(|value| SIGNAL.signal(*value));

        loop {
            last_signal = with_timeout(Duration::from_secs(60), SIGNAL.wait()).await.ok();

            info!("Fetching light groups");
            match with_timeout(Duration::from_secs(5), fetch_group(&mut http, &mut bridge_home)).await {
                Ok(Err(e)) => {
                    error!("Hue Bridge failure: {}", e);
                    break;
                }
                Err(_) => {
                    error!("Hue Bridge timeout");
                    break;
                }
                _ => {}
            }

            match last_signal {
                Some(SignalCommand::ChangeScene(scene_index)) => {
                    info!("Changing to scene {}", scene_index);
                    if scene_index as usize >= scenes.len() {
                        info!("Scene index {} out of range", scene_index);
                        continue;
                    }
                    match with_timeout(Duration::from_secs(5), toggle_scene(&mut http, &scenes[scene_index as usize])).await {
                        Ok(Err(e)) => {
                            error!("Hue Bridge failure: {}", e);
                            break;
                        }
                        Err(e) => {
                            error!("Hue Bridge timeout: {}", e);
                            break;
                        }
                        _ => {}
                    }
                }
                Some(SignalCommand::ToggleLights(turn_on)) if bridge_home.on.on != turn_on.into() => {
                    info!("Toggling lights {}", if turn_on.into() { "ON" } else { "OFF" });
                    match with_timeout(Duration::from_secs(5), toggle_group(&mut http, &mut bridge_home, turn_on.into())).await {
                        Ok(Err(e)) => {
                            error!("Hue Bridge failure: {}", e);
                            break;
                        }
                        Err(e) => {
                            error!("Hue Bridge timeout: {}", e);
                            break;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn signal(cmd: SignalCommand) {
    info!("Bridge signal: {:?}", cmd);
    SIGNAL.signal(cmd);
}

pub async fn fetch_group<>(
    http: &mut Http<'_>,
    group: &mut GroupedLight,
) -> Result<(), reqwless::Error> {
    get_group(http, &group.id).await.map(|g| {
        *group = g;
    })?;
    Ok(())
}

pub async fn get_groups(http: &mut Http<'_>) -> Result<Vec<GroupedLight>, reqwless::Error> {
    // Safety: this buffer is only accessed from this async task before await points
    // that yield control back to the executor, so we ensure exclusive access.
    let mut buffer = [0u8; 4096]; 

    let http_req = http
        .get("/resource/grouped_light")
        .headers(&HEADERS);

    let response = http_req.send(&mut buffer).await?;
    
    let (content, _) = serde_json_core::from_slice::<HueResponse<GroupedLight>>(
        response.body().read_to_end().await?
    ).map_err(|_| reqwless::Error::Codec)?;

    Ok(content.data)
}

pub async fn get_group(http: &mut Http<'_>, group_id: &uuid::Uuid) -> Result<GroupedLight, reqwless::Error> {
    // Safety: this buffer is only accessed from this async task before await points
    // that yield control back to the executor, so we ensure exclusive access.
    let mut buffer = [0u8; 4096]; 

    let mut url: String<64> = String::new();
    write!(url, "/resource/grouped_light/{}", group_id).unwrap();

    let http_req = http
        .get(&url) 
        .headers(&HEADERS);

    let response = http_req.send(&mut buffer).await?;
    let (content, _) = serde_json_core::from_slice::<HueResponse<GroupedLight>>(
        response.body().read_to_end().await?
    ).map_err(|_| reqwless::Error::Codec)?;

    Ok(content.data.into_iter().next().unwrap())
}

pub async fn toggle_group(
    http: &mut Http<'_>,
    group: &mut GroupedLight,
    on: bool,
) -> Result<(), reqwless::Error> {
    
    let mut buffer = [0u8; 4096]; 
    
    let mut url: String<64> = String::new();
    write!(url, "/resource/grouped_light/{}", group.id).unwrap();

    let mut body: String<24> = String::new();
    write!(body, "{{\"on\":{{\"on\":{}}}}}", if on { "true" } else { "false" }).unwrap();
    
    let http_req = http
        .put(&url) 
        .headers(&HEADERS)
        .body(body.as_bytes());
    let response = http_req.send(&mut buffer).await?;
    let _ = response.body().discard().await?;

    group.on.on = on;
    Ok(())
}

pub async fn get_scenes(http: &mut Http<'_>) -> Result<Vec<Scene>, reqwless::Error> {
    // Safety: this buffer is only accessed from this async task before await points
    // that yield control back to the executor, so we ensure exclusive access.
    let mut buffer = [0u8; 16384]; 

    let http_req = http
        .get("/resource/scene")
        .headers(&HEADERS);

    let response = http_req.send(&mut buffer).await?;
    
    let (content, _) = serde_json_core::from_slice::<HueResponse<Scene>>(
        response.body().read_to_end().await?
    ).map_err(|_| reqwless::Error::Codec)?;
    
    Ok(content.data)
}

pub async fn toggle_scene(http: &mut Http<'_>, scene: &Scene) -> Result<(), reqwless::Error> {
    let mut buffer = [0u8; 4096]; 
    
    let mut url: String<64> = String::new();
    write!(url, "/resource/scene/{}", scene.id).unwrap();

    let body = b"{\"recall\":{\"action\":\"active\"}}";
    
    let http_req = http
        .put(&url) 
        .headers(&HEADERS)
        .body(body.as_slice());
    let response = http_req.send(&mut buffer).await?;
    let _ = response.body().discard().await?;

    Ok(())
}