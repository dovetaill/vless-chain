use crate::management::Channels;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

pub async fn telegram(channels: &Channels, message: &str) -> Result<()> {
    channels.validate()?;
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(format!(
            "https://api.telegram.org/bot{}/sendMessage",
            channels.telegram_token
        ))
        .json(&serde_json::json!({"chat_id":channels.telegram_chat,"text":message.chars().take(4000).collect::<String>()}))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Telegram 请求失败：{}", e.without_url()))?;
    let status = response.status();
    let result: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));
    let detail = result["description"].as_str().unwrap_or("");
    ensure!(
        status.is_success() && result["ok"] == true,
        "Telegram 拒绝通知（HTTP {}{}）",
        status.as_u16(),
        if detail.is_empty() {
            String::new()
        } else {
            format!("：{detail}")
        }
    );
    Ok(())
}

pub fn webhook_payload(url: &url::Url, message: &str) -> serde_json::Value {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let discord = (host == "discord.com"
        || host == "discordapp.com"
        || host.ends_with(".discord.com")
        || host.ends_with(".discordapp.com"))
        && url.path().starts_with("/api/webhooks/");
    if discord {
        let content: String = message.chars().take(1900).collect();
        serde_json::json!({ "content": content })
    } else {
        let text: String = message.chars().take(4000).collect();
        serde_json::json!({
            "text": text,
            "content": text,
            "msg_type": "text",
            "source": "chain-panel"
        })
    }
}

pub async fn webhook(channels: &Channels, message: &str) -> Result<()> {
    channels.validate()?;
    let url = url::Url::parse(&channels.webhook_url)?;
    let host = url.host_str().ok_or_else(|| anyhow::anyhow!("Webhook 缺少主机名"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup_host = host.trim_matches(['[', ']']).to_owned();
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((lookup_host.as_str(), port))
        .await
        .map_err(|e| anyhow::anyhow!("Webhook 域名解析失败：{e}"))?
        .collect();
    ensure!(!resolved.is_empty(), "Webhook 主机无可用地址");
    ensure!(
        resolved.iter().all(|addr| crate::rules::public_ip(addr.ip())),
        "Webhook 解析到非公网地址，已拒绝发送"
    );
    let payload = webhook_payload(&url, message);
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none());
    if lookup_host.parse::<std::net::IpAddr>().is_err() {
        builder = builder.resolve_to_addrs(&lookup_host, &resolved);
    }
    let response = builder
        .build()?
        .post(url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Webhook 请求失败：{}", e.without_url()))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "Webhook 返回异常状态（HTTP {}）",
        status.as_u16()
    );
    Ok(())
}

pub async fn telegram_updates(channels: &Channels, offset: Option<i64>) -> Result<(i64, Vec<String>, bool)> {
    channels.validate()?;
    let mut body = serde_json::json!({
        "timeout": 0,
        "limit": 5,
        "allowed_updates": ["message"],
    });
    if let Some(off) = offset {
        body["offset"] = serde_json::json!(off);
    } else {
        body["offset"] = serde_json::json!(-1);
    }
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(format!(
            "https://api.telegram.org/bot{}/getUpdates",
            channels.telegram_token
        ))
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Telegram getUpdates 失败：{}", e.without_url()))?;
    if response.status().as_u16() == 409 {
        return Ok((offset.unwrap_or(0), Vec::new(), true));
    }
    let status = response.status();
    let result: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));
    ensure!(
        status.is_success() && result["ok"] == true,
        "Telegram getUpdates 返回 HTTP {}",
        status.as_u16()
    );
    let mut next_offset = offset.unwrap_or(0);
    let mut commands = Vec::new();
    let expected_chat = channels.telegram_chat.trim();
    for item in result["result"].as_array().into_iter().flatten() {
        if let Some(update_id) = item["update_id"].as_i64() {
            next_offset = next_offset.max(update_id.saturating_add(1));
        }
        if offset.is_none() {
            // Initial sync skips historical backlog before panel startup.
            continue;
        }
        let chat_matches = match &item["message"]["chat"]["id"] {
            serde_json::Value::Number(n) => n.to_string() == expected_chat,
            serde_json::Value::String(s) => s.trim() == expected_chat,
            _ => false,
        };
        if chat_matches
            && let Some(text) = item["message"]["text"].as_str()
            && text.trim_start().starts_with('/')
        {
            commands.push(text.trim().to_owned());
        }
    }
    Ok((next_offset, commands, false))
}

fn reply(stream: &mut impl Read, expected: u16) -> Result<()> {
    let mut total = 0;
    loop {
        let mut line = Vec::new();
        loop {
            let mut byte = [0];
            stream.read_exact(&mut byte)?;
            total += 1;
            ensure!(total < 16384, "SMTP 响应过长");
            line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        ensure!(line.len() >= 4, "SMTP 响应无效");
        let code = std::str::from_utf8(&line[..3])?.parse::<u16>()?;
        ensure!(code == expected, "SMTP 返回 {code}，预期 {expected}");
        if line[3] == b' ' {
            return Ok(());
        }
        ensure!(line[3] == b'-', "SMTP 响应无效");
    }
}
fn command(stream: &mut (impl Read + Write), text: &str, expected: u16) -> Result<()> {
    stream.write_all(text.as_bytes())?;
    stream.flush()?;
    reply(stream, expected)
}

pub fn email(channels: &Channels, message: &str) -> Result<()> {
    channels.validate()?;
    let addresses: Vec<_> = (channels.smtp_host.as_str(), channels.smtp_port)
        .to_socket_addrs()?
        .collect();
    ensure!(!addresses.is_empty(), "SMTP 主机无地址");
    let mut last_err = None;
    let mut connected = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut tcp = match connected {
        Some(stream) => stream,
        None => return Err(last_err.unwrap().into()),
    };
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(15)))?;
    if channels.smtp_starttls {
        reply(&mut tcp, 220)?;
        command(&mut tcp, "EHLO chain-panel\r\n", 250)?;
        command(&mut tcp, "STARTTLS\r\n", 220)?;
    }
    let mut tls = openssl::ssl::SslConnector::builder(openssl::ssl::SslMethod::tls())?;
    // Vendored OpenSSL may use a different default trust directory than the host OS.
    for bundle in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ] {
        if std::path::Path::new(bundle).is_file() {
            tls.set_ca_file(bundle)?;
            break;
        }
    }
    let tls = tls.build();
    let mut stream = tls.connect(&channels.smtp_host, tcp)?;
    if !channels.smtp_starttls {
        reply(&mut stream, 220)?;
    }
    command(&mut stream, "EHLO chain-panel\r\n", 250)?;
    if !channels.smtp_user.is_empty() {
        let credentials = STANDARD.encode(format!(
            "\0{}\0{}",
            channels.smtp_user, channels.smtp_password
        ));
        command(&mut stream, &format!("AUTH PLAIN {credentials}\r\n"), 235)?;
    }
    command(
        &mut stream,
        &format!("MAIL FROM:<{}>\r\n", channels.mail_from),
        250,
    )?;
    command(
        &mut stream,
        &format!("RCPT TO:<{}>\r\n", channels.mail_to),
        250,
    )?;
    command(&mut stream, "DATA\r\n", 354)?;
    let encoded = STANDARD.encode(message);
    let body = encoded
        .as_bytes()
        .chunks(76)
        .map(|s| std::str::from_utf8(s).unwrap())
        .collect::<Vec<_>>()
        .join("\r\n");
    let subject = STANDARD.encode("Chain Panel 运维通知");
    command(
        &mut stream,
        &format!(
            "From: <{}>\r\nTo: <{}>\r\nSubject: =?UTF-8?B?{subject}?=\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{body}\r\n.\r\n",
            channels.mail_from, channels.mail_to
        ),
        250,
    )?;
    let _ = command(&mut stream, "QUIT\r\n", 221);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn smtp_multiline_and_failure() {
        assert!(reply(&mut &b"250-example\r\n250 AUTH PLAIN\r\n"[..], 250).is_ok());
        assert!(reply(&mut &b"535 authentication failed\r\n"[..], 235).is_err());
        let channels = Channels {
            mail_from: "a@b\r\nBcc:x@y".into(),
            ..Default::default()
        };
        assert!(channels.validate().is_err());
        let discord = url::Url::parse("https://discord.com/api/webhooks/123/abc").unwrap();
        let p = webhook_payload(&discord, "hello");
        assert_eq!(p, serde_json::json!({"content": "hello"}));
        let generic = url::Url::parse("https://hooks.slack.com/services/T/B/X").unwrap();
        let g = webhook_payload(&generic, "alert");
        assert_eq!(g["text"], "alert");
        let loopback_hook = Channels {
            webhook_url: "https://127.0.0.1/hook".into(),
            ..Default::default()
        };
        assert!(loopback_hook.validate().is_err());
    }
}
