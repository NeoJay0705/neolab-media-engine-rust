//! RTMP ingest (design §5): codecs (`amf0`, `chunk`, `handshake`, `errors`), the connection state machine, the server,
//! the lifecycle observer and the media sink interface. The PROXY protocol parser is `proxy`;
//! `prefixed` is the stream RTMPS runs TLS over (the bytes read behind the PROXY header, then the socket).

pub mod amf0;
pub mod chunk;
pub mod connection;
pub mod errors;
pub mod handshake;
pub mod lifecycle;
pub mod prefixed;
pub mod proxy;
pub mod server;
pub mod sink;
