use serde::Serialize;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, time::timeout};

const CONNECT: Duration = Duration::from_secs(5);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub stage: &'static str,
    pub result: &'static str,
    pub message: String,
    pub elapsed_ms: Option<u64>,
}

impl Check {
    fn new(stage: &'static str, result: &'static str, message: impl Into<String>) -> Self {
        Self {
            stage,
            result,
            message: message.into(),
            elapsed_ms: None,
        }
    }

    fn timed(mut self, start: Instant) -> Self {
        self.elapsed_ms = Some(start.elapsed().as_millis() as u64);
        self
    }
}

async fn resolve_public(host: &str, port: u16) -> Result<Vec<SocketAddr>, &'static str> {
    let resolved = timeout(CONNECT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| "Истекло время ожидания DNS.")?
        .map_err(|_| "Системный DNS не вернул адрес.")?;
    let addresses: Vec<_> = resolved.take(33).collect();
    if addresses.is_empty() {
        return Err("DNS вернул пустой список адресов.");
    }
    if addresses.len() > 32
        || addresses
            .iter()
            .any(|addr| !crate::catalog::public_ip(addr.ip()))
    {
        return Err("DNS вернул локальные, специальные или слишком многочисленные адреса.");
    }
    Ok(addresses)
}

async fn fetch(host: &str, addresses: &[SocketAddr]) -> Result<reqwest::StatusCode, &'static str> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, addresses)
        .connect_timeout(CONNECT)
        .timeout(Duration::from_secs(7))
        .build()
        .map_err(|_| "Не удалось создать клиент HTTPS.")?;
    client
        .get(format!("https://{host}/"))
        .send()
        .await
        .map(|response| response.status())
        .map_err(|error| {
            if error.is_timeout() {
                "Истекло время ожидания HTTP-ответа."
            } else {
                "Не получены заголовки новой HTTPS-сессии."
            }
        })
}

pub async fn available(host: &str) -> bool {
    let Ok(addresses) = resolve_public(host, 443).await else {
        return false;
    };
    fetch(host, &addresses)
        .await
        .is_ok_and(|status| status.is_success())
}

async fn tcp(addresses: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last_error = None;
    for addr in addresses {
        match timeout(Duration::from_millis(1400), TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = error.raw_os_error(),
            Err(_) => last_error = None,
        }
    }
    Err(match last_error {
        Some(code) => format!("TCP-подключение к порту отклонено или недоступно (код ОС {code})."),
        None => "Истекло время ожидания TCP-подключения.".into(),
    })
}

async fn web_checks(host: &str) -> Vec<Check> {
    let mut checks = Vec::with_capacity(4);
    let time = Instant::now();
    let addresses = match resolve_public(host, 443).await {
        Ok(addresses) => {
            checks.push(
                Check::new(
                    "DNS",
                    "ok",
                    format!(
                        "Системный DNS вернул публичные адреса ({})",
                        addresses.len()
                    ),
                )
                .timed(time),
            );
            addresses
        }
        Err(message) => {
            checks.push(Check::new("DNS", "failed", message).timed(time));
            return append_skipped(checks, &["TCP", "TLS", "HTTPS"], "Ожидается результат DNS.");
        }
    };
    let time = Instant::now();
    let stream = match timeout(CONNECT, tcp(&addresses)).await {
        Ok(Ok(stream)) => {
            checks
                .push(Check::new("TCP", "ok", "Установлено соединение с портом 443.").timed(time));
            stream
        }
        result => {
            let message = match result {
                Ok(Err(message)) => message,
                _ => "Истекло время ожидания TCP-подключения.".into(),
            };
            checks.push(Check::new("TCP", "failed", message).timed(time));
            return append_skipped(
                checks,
                &["TLS", "HTTPS"],
                "Требуется открытое TCP-соединение.",
            );
        }
    };
    let address = stream.peer_addr().ok();
    let time = Instant::now();
    let tls = match native_tls::TlsConnector::new() {
        Ok(connector) => match timeout(
            CONNECT,
            tokio_native_tls::TlsConnector::from(connector).connect(host, stream),
        )
        .await
        {
            Ok(Ok(_)) => Check::new(
                "TLS",
                "ok",
                "Рукопожатие завершено, Windows приняла сертификат для домена.",
            ),
            Ok(Err(_)) => Check::new(
                "TLS",
                "failed",
                "Не удалось завершить рукопожатие TLS или подтвердить сертификат домена.",
            ),
            Err(_) => Check::new("TLS", "failed", "Истекло время ожидания TLS."),
        },
        Err(_) => Check::new(
            "TLS",
            "failed",
            "Не удалось инициализировать системный TLS.",
        ),
    };
    let tls_ok = tls.result == "ok";
    checks.push(tls.timed(time));
    if !tls_ok {
        return append_skipped(
            checks,
            &["HTTPS"],
            "Сначала нужно установить защищённое соединение.",
        );
    }
    let time = Instant::now();
    let pinned = address.as_slice();
    let http = match fetch(
        host,
        if pinned.is_empty() {
            &addresses
        } else {
            pinned
        },
    )
    .await
    {
        Ok(status) if status.is_success() => Check::new(
            "HTTPS",
            "ok",
            format!("Главная страница вернула HTTP {status}."),
        ),
        Ok(status) if status.is_redirection() => Check::new(
            "HTTPS",
            "partial",
            format!("HTTP {status}, сервер перенаправляет. Переход не проверялся."),
        ),
        Ok(status) => Check::new("HTTPS", "failed", format!("Сервер ответил HTTP {status}.")),
        Err(message) => Check::new("HTTPS", "failed", message),
    };
    checks.push(http.timed(time));
    checks
}

fn append_skipped(
    mut checks: Vec<Check>,
    stages: &[&'static str],
    reason: &'static str,
) -> Vec<Check> {
    checks.extend(
        stages
            .iter()
            .map(|stage| Check::new(stage, "skipped", reason)),
    );
    checks
}

pub async fn report(host: &str, udp: bool, test: Option<&str>) -> Vec<Check> {
    let (mut checks, udp) = tokio::join!(web_checks(host), async {
        if udp {
            let start = Instant::now();
            let endpoints = match resolve_public("stun.cloudflare.com", 3478).await {
                Ok(endpoints) => endpoints,
                Err(message) => return Check::new("UDP", "failed", message).timed(start),
            };
            let Some(target) = endpoints.into_iter().find(SocketAddr::is_ipv4) else {
                return Check::new("UDP", "skipped", "У контрольного STUN нет адреса IPv4.")
                    .timed(start);
            };
            let report =
                tokio::task::spawn_blocking(move || crate::discord::udp_test_at(target)).await;
            return match report {
                Ok(data) => {
                    let result = if data.received == 0 {
                        "failed"
                    } else if data.received == 3 {
                        "ok"
                    } else {
                        "partial"
                    };
                    let message = match data.average_ms {
                        Some(avg) => format!("Контрольный STUN Cloudflare: {}/{} ответов, в среднем {avg} мс. Это общий тест UDP.", data.received, data.sent),
                        None => data.error.unwrap_or("Ответ STUN по UDP не получен.").into(),
                    };
                    Check::new("UDP", result, message).timed(start)
                }
                Err(_) => Check::new(
                    "UDP",
                    "failed",
                    "Не удалось выполнить контрольную проверку STUN.",
                )
                .timed(start),
            };
        }
        Check::new(
            "UDP",
            "skipped",
            "Для этого профиля нет отдельной проверки UDP.",
        )
    });
    checks.push(udp);
    checks.push(Check::new(
        "Функции сервиса",
        "manual",
        test.unwrap_or("Откройте сайт в браузере и проверьте действие, которое не работает."),
    ));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_dns_is_rejected_and_tcp_requires_a_listener() {
        tauri::async_runtime::block_on(async {
            assert!(resolve_public("localhost", 443).await.is_err());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            assert!(tcp(&[addr]).await.is_ok());
            drop(listener);
            assert!(timeout(CONNECT, tcp(&[addr])).await.unwrap().is_err());
        });
    }
}
