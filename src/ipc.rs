//! 引擎与界面之间的本机 IPC。
//!
//! 传输是本机回环 TCP 加一次性票据：引擎监听 `127.0.0.1` 的临时端口，把端口和
//! 32 字节票据写进配置目录的 `engine.endpoint`（仅本用户可读），界面连上后首行
//! 出示票据才开始收状态。这样不必为一个进程间通道写 Windows 命名管道和 Unix
//! socket 两套 FFI，两边用同一份代码，也能在任意平台上端到端测试；
//! 安全边界仍然是“同一个用户”——票据文件与 `settings.json` 同目录、同权限。

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smol::channel::{Receiver, Sender, unbounded};

use crate::session::{Command, CommandSender, State};
use crate::storage;

const ENDPOINT_FILE: &str = "engine.endpoint";
const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    token: String,
}

fn endpoint_path() -> PathBuf {
    storage::config_dir().join(ENDPOINT_FILE)
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("系统随机数不可用");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 退出前删掉端点文件；`process::exit` 不会触发 `Drop`。
pub fn remove_endpoint() {
    let _ = std::fs::remove_file(endpoint_path());
}

/// 引擎侧：监听连接、向所有界面推送状态。
pub struct Server {
    listener: Arc<TcpListener>,
    token: String,
    clients: Arc<Mutex<Vec<Sender<Arc<State>>>>>,
    latest: Arc<Mutex<Arc<State>>>,
}

impl Server {
    /// 绑定回环端口并写下票据文件。
    pub fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let token = new_token();
        write_endpoint(&Endpoint {
            port,
            token: token.clone(),
        })?;
        Ok(Self {
            listener: Arc::new(listener),
            token,
            clients: Arc::new(Mutex::new(Vec::new())),
            latest: Arc::new(Mutex::new(Arc::new(State::default()))),
        })
    }

    /// 起接受连接的线程；`commands` 收到界面发来的命令。
    pub fn spawn(self: &Arc<Self>, commands: CommandSender) {
        let server = self.clone();
        std::thread::spawn(move || {
            for stream in server.listener.incoming() {
                let Ok(stream) = stream else { continue };
                let server = server.clone();
                let commands = commands.clone();
                std::thread::spawn(move || server.serve(stream, commands));
            }
        });
    }

    /// 推送一次状态快照给所有界面。
    pub fn publish(&self, state: Arc<State>) {
        *self.latest.lock().unwrap() = state.clone();
        let mut clients = self.clients.lock().unwrap();
        // 写线程已经退出的连接在这里被清掉。
        clients.retain(|client| client.try_send(state.clone()).is_ok());
    }

    fn serve(&self, stream: TcpStream, commands: CommandSender) {
        let Ok(peer) = stream.try_clone() else { return };
        let mut reader = BufReader::new(peer);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim_end() != self.token {
            return;
        }
        let Ok(_) = stream.set_nodelay(true) else {
            return;
        };
        let (updates, pending) = unbounded::<Arc<State>>();
        if updates
            .try_send(self.latest.lock().unwrap().clone())
            .is_err()
        {
            return;
        }
        {
            self.clients.lock().unwrap().push(updates);
        }

        // 写线程：状态 → socket。
        let Ok(writer_stream) = stream.try_clone() else {
            return;
        };
        std::thread::spawn(move || {
            let mut writer = writer_stream;
            while let Ok(state) = pending.recv_blocking() {
                let Ok(mut line) = serde_json::to_vec(&*state) else {
                    continue;
                };
                line.push(b'\n');
                if writer.write_all(&line).is_err() {
                    return;
                }
            }
        });

        // 读线程就是当前线程：命令 → 引擎。
        for line in reader.lines() {
            let Ok(line) = line else { return };
            if line.trim().is_empty() {
                continue;
            }
            let command = match serde_json::from_str::<Command>(&line) {
                Ok(command) => command,
                Err(error) => {
                    // 版本不一致时最可能出现在这里：界面发来的命令引擎看不懂。
                    crate::storage::append_log(&format!("无法解析界面发来的命令：{error}"));
                    continue;
                }
            };
            commands.send(command);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(endpoint_path());
    }
}

fn write_endpoint(endpoint: &Endpoint) -> std::io::Result<()> {
    let path = endpoint_path();
    let _ = std::fs::create_dir_all(storage::config_dir());
    let bytes = serde_json::to_vec(endpoint).expect("端点配置可以序列化");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(&bytes)
}

fn read_endpoint() -> std::io::Result<Endpoint> {
    // 服务模式写在机器级目录，优先；用户级引擎（开发用）其次。
    for path in [storage::machine_dir().join(ENDPOINT_FILE), endpoint_path()] {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        return serde_json::from_slice(&bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "没有找到引擎端点文件",
    ))
}

/// 界面侧：连接引擎，收状态快照，发命令。
pub struct Client {
    writer: Mutex<TcpStream>,
    pub states: Receiver<Arc<State>>,
}

impl Client {
    /// 连接正在运行的引擎；没有引擎或票据过期时返回错误。
    pub fn connect() -> std::io::Result<Self> {
        let endpoint = read_endpoint()?;
        let address = (Ipv4Addr::LOCALHOST, endpoint.port);
        let mut stream = TcpStream::connect_timeout(&address.into(), CONNECT_TIMEOUT)?;
        stream.set_nodelay(true)?;
        stream.write_all(format!("{}\n", endpoint.token).as_bytes())?;

        let reader_stream = stream.try_clone()?;
        let (sender, states) = unbounded::<Arc<State>>();
        std::thread::spawn(move || {
            for line in BufReader::new(reader_stream).lines() {
                let Ok(line) = line else { return };
                let Ok(state) = serde_json::from_str::<State>(&line) else {
                    continue;
                };
                if sender.try_send(Arc::new(state)).is_err() {
                    return;
                }
            }
            // 读线程结束 = 引擎退出或掉线，界面据此收尾。
        });
        Ok(Self {
            writer: Mutex::new(stream),
            states,
        })
    }

    /// 发一条命令。写失败说明连接已经废了（引擎重启过），界面据此提示重新连接。
    pub fn send(&self, command: Command) -> Result<(), String> {
        let mut line = serde_json::to_vec(&command).map_err(|error| error.to_string())?;
        line.push(b'\n');
        let mut writer = self.writer.lock().unwrap();
        writer
            .write_all(&line)
            .map_err(|error| format!("发送失败：{error}"))
    }
}
