# WebTransport (Experimental)

The WebTransport API is experimental: the session protocol is not fully implemented yet. Do not rely on it in production, and interoperability with all WebTransport clients is not guaranteed.

## Enabling

The experimental feature must be enabled explicitly; neither `http3` nor `full` includes it:

```toml
[dependencies]
potato = { version = "0.3.25", features = ["webtransport"] }
```

## Server

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:4433");

    server.configure(|ctx| {
        ctx.use_webtransport("/wt", |session| async move {
            println!("new WebTransport session: {:?}", session.remote_addr());

            while let Ok(Some(mut stream)) = session.accept_bi().await {
                if stream.send(b"ok").await.is_ok() {
                    let _ = stream.finish().await;
                }
            }
        });
    });

    server.serve_http3("cert.pem", "key.pem").await
}
```

## Client

The client only accepts a URL and does not support custom headers:

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let wt = potato::webtransport!("https://server.com/wt").await?;
    let mut stream = wt.open_bi().await?;

    stream.send(b"request").await?;
    if let Some(response) = stream.recv().await? {
        println!("response: {:?}", String::from_utf8_lossy(&response));
    }

    Ok(())
}
```

## Current API

`WebTransportSession` provides `accept_bi`, `accept_uni`, `open_bi`, `open_uni`, `send_datagram`, `recv_datagram`, `remote_addr`, and `close`.

`WebTransportStream` provides `send`, `recv`, and `finish`; dropping it resets the underlying QUIC stream.

The `WebTransport` client provides `connect`, `open_bi`, `open_uni`, `accept_uni`, `send_datagram`, and `recv_datagram`.

## Notes

1. `serve_http3` is required, with a valid TLS certificate.
2. Make sure the firewall allows the corresponding UDP port.
3. The current implementation covers only the minimal HTTP/3 CONNECT and QUIC stream/datagram paths; WebTransport capsules, session IDs, and close semantics are not fully implemented.

## Example Code

For complete examples, see:

- [20_webtransport_server.rs](https://github.com/fawdlstty/potato/blob/master/examples/server/20_webtransport_server.rs)
- [08_webtransport_client.rs](https://github.com/fawdlstty/potato/blob/master/examples/client/08_webtransport_client.rs)
