//! 启动独立插件进程，通过公开 SDK 注册准入、完成观察、重试与管理能力

mod app;
mod management;
mod routing;
mod settings;

use std::{error::Error, sync::Arc};

use cpr_cyber_session_block::{policy::Config, store::migrate};
#[cfg(unix)]
use std::{
    io::{stdin, stdout},
    os::fd::AsFd,
};
use tokio::io::{BufReader, BufWriter};
#[cfg(not(unix))]
use tokio::io::{stdin, stdout};
#[cfg(unix)]
use tokio::net::unix::pipe::{Receiver, Sender};

use gateway_plugin_sdk::{
    Manifest,
    client::{
        Empty, PluginBuilder, PluginSession, RequestCall, SessionConfig, TypedReply, methods,
    },
};

use app::App;
use settings::SettingsControl;

/// 连接宿主的标准管道，校验清单后运行插件会话
/// @return 正常关闭或握手、配置、协议错误
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    // 宿主通过匿名管道发送 RPC。用事件循环处理就绪通知，避免每次短读写都切换阻塞线程
    #[cfg(unix)]
    let (input, output) = (
        Receiver::from_owned_fd(stdin().as_fd().try_clone_to_owned()?)?,
        Sender::from_owned_fd(stdout().as_fd().try_clone_to_owned()?)?,
    );
    #[cfg(not(unix))]
    let (input, output) = (stdin(), stdout());
    // 合并同一帧的短读写，帧边界仍由 SDK 主动刷新，避免等待下一次调用
    let session = PluginSession::accept(
        BufReader::with_capacity(16 * 1024, input),
        BufWriter::new(output),
        SessionConfig::default(),
    )
    .await?;
    let manifest = Manifest::from_author_slice(include_bytes!("../plugin.json"))?;
    if session.handshake().plugin_id != manifest.plugin_id()?
        || session.handshake().contributes != manifest.contributes
    {
        return Err("插件握手身份不匹配".into());
    }
    let config: Config = serde_json::from_value(session.handshake().configuration.clone())?;
    config.validate()?;
    let app = Arc::new(App::new(
        config,
        SettingsControl::new(
            session.handshake().instance_id.clone(),
            session.handshake().artifact_sha256.clone(),
        ),
    ));
    let middleware = Arc::clone(&app);
    let retry = Arc::clone(&app);
    let maintenance = Arc::clone(&app);
    let observer = Arc::clone(&app);
    let plugin = PluginBuilder::from_manifest(manifest)?
        .middleware(move |call: RequestCall| {
            let app = Arc::clone(&middleware);
            async move { app.middleware(call).await }
        })?
        .on(methods::RETRY_DECISION, move |call| {
            let app = Arc::clone(&retry);
            async move { app.retry(call).await }
        })?
        .on(methods::OBSERVE, move |call| {
            let app = Arc::clone(&observer);
            async move { app.observe(call).await }
        })?
        .on(methods::RECONCILE, move |call| {
            let app = Arc::clone(&maintenance);
            async move {
                app.reconcile(&call.host, None).await?;
                Ok(TypedReply::new(Empty {}))
            }
        })?
        .on(methods::STATE_MIGRATE, |call| async move {
            Ok(TypedReply::new(migrate(call.request)?))
        })?
        .management(management::registration(), move |call| {
            let app = Arc::clone(&app);
            async move { management::handle(&app, call).await }
        })?
        .build()?;
    session.run(plugin).await?;
    Ok(())
}
