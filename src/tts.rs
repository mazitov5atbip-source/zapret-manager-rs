//! Edge TTS (Microsoft Read Aloud): синтез русской речи нейроголосами.
//! Протокол совместим с msedge-tts / edge-tts; транспорт — tungstenite + native-tls (Schannel),
//! без rustls/aws-lc/tokio.

use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::http::header;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::Message;

use crate::tts_drm;

const WSS_URL: &str = "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1?TrustedClientToken=6A5AA1D4EAFF4E9FB37E23D68491D6F4&ConnectionId=";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36 Edg/155.0.0.0";
const SEC_MS_GEC_VERSION: &str = "2-155.0.4283.45";
const ORIGIN: &str = "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold";
/// 24 кГц, 96 кбит/с, моно MP3 (лучше дефолтных 48 кбит/с).
pub const AUDIO_FORMAT: &str = "audio-24khz-96kbitrate-mono-mp3";

pub const DEFAULT_VOICE: &str = "ru-RU-DmitryNeural";
pub const VOICES: [(&str, &str); 2] = [
    ("ru-RU-DmitryNeural", "Дмитрий (мужской)"),
    ("ru-RU-SvetlanaNeural", "Светлана (женский)"),
];

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn set_timeout(ws: &tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>, timeout_secs: u64) {
    let d = Duration::from_secs(timeout_secs.max(5));
    match ws.get_ref() {
        MaybeTlsStream::NativeTls(s) => {
            let _ = s.get_ref().set_read_timeout(Some(d));
            let _ = s.get_ref().set_write_timeout(Some(d));
        }
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(d));
            let _ = s.set_write_timeout(Some(d));
        }
        _ => {}
    }
}

/// Синтезирует текст в MP3 (AUDIO_FORMAT). rate — в процентах (-50..+100), pitch — в Гц, volume — в процентах.
pub fn synthesize(
    text: &str,
    voice: &str,
    rate: i32,
    pitch: i32,
    volume: i32,
    timeout_secs: u64,
) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("пустой текст для озвучки".to_string());
    }
    let conn_id = uuid::Uuid::new_v4().simple().to_string();
    let gec = tts_drm::generate_sec_ms_gec();
    let url = format!(
        "{}{}&Sec-MS-GEC={}&Sec-MS-GEC-Version={}",
        WSS_URL, conn_id, gec, SEC_MS_GEC_VERSION
    );
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("edge-tts: некорректный запрос: {}", e))?;
    {
        let headers = request.headers_mut();
        headers.insert(header::PRAGMA, "no-cache".parse().unwrap());
        headers.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
        headers.insert(header::USER_AGENT, USER_AGENT.parse().unwrap());
        headers.insert(header::ORIGIN, ORIGIN.parse().unwrap());
    }
    let (mut ws, _resp) = tungstenite::connect(request)
        .map_err(|e| format!("edge-tts: не удалось подключиться: {}", e))?;
    set_timeout(&ws, timeout_secs);

    let config_msg = format!(
        "X-Timestamp:{}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n{{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"true\"}},\"outputFormat\":\"{}\"}}}}}}}}",
        chrono::Local::now().to_rfc2822(),
        AUDIO_FORMAT
    );
    ws.send(Message::Text(config_msg.into()))
        .map_err(|e| format!("edge-tts: ошибка отправки конфигурации: {}", e))?;

    let ssml = format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='ru-RU'><voice name='{}'><prosody pitch='{:+}Hz' rate='{:+}%' volume='{:+}%'>{}</prosody></voice></speak>",
        voice,
        pitch,
        rate,
        volume,
        xml_escape(text)
    );
    let ssml_msg = format!(
        "X-RequestId:{}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{}\r\nPath:ssml\r\n\r\n{}",
        uuid::Uuid::new_v4().simple(),
        chrono::Local::now().to_rfc2822(),
        ssml
    );
    ws.send(Message::Text(ssml_msg.into()))
        .map_err(|e| format!("edge-tts: ошибка отправки текста: {}", e))?;

    let mut audio: Vec<u8> = Vec::new();
    let mut turn_start = false;
    let mut response = false;
    let mut turn_end = false;
    while !turn_end {
        let msg = ws
            .read()
            .map_err(|e| format!("edge-tts: ошибка чтения ответа: {}", e))?;
        match msg {
            Message::Text(t) => {
                let s = t.as_str();
                if s.contains("turn.end") {
                    turn_end = true;
                } else if s.contains("turn.start") {
                    turn_start = true;
                } else if s.contains("response") {
                    response = true;
                }
                // audio.metadata и прочие служебные сообщения игнорируем
            }
            Message::Binary(bytes) => {
                if bytes.len() >= 2 && (turn_start || response) {
                    let header_len = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
                    let start = header_len + 2;
                    if start <= bytes.len() {
                        audio.extend_from_slice(&bytes[start..]);
                    }
                }
            }
            Message::Close(_) => break,
            Message::Ping(payload) => {
                let _ = ws.send(Message::Pong(payload));
            }
            _ => {}
        }
    }
    let _ = ws.close(None);
    if audio.is_empty() {
        return Err("edge-tts: сервис вернул пустое аудио".to_string());
    }
    Ok(audio)
}
