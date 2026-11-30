//! Real account TURN and WSS on owned loopback sockets. No desktop or firewall changes.
use super::*;
use std::path::PathBuf;
use uu_media::{RawFrame, Timestamp, VideoEncoder};

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn account_turn_credentials_from_wss_choose_direct_then_relay_and_decode_video() {
    let root = tempfile::tempdir().unwrap();
    let lab = crate::internet::test_support::AccountLab::start(root.path(), Some(crate::internet::relay::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        public_ip: "127.0.0.1".parse().unwrap(),
        min_port: 53000,
        max_port: 53127,
    })).await.unwrap();
    let host = lab.enroll("Owned host").unwrap();
    let viewer = lab.enroll("Owned viewer").unwrap();
    let host_id = crate::internet::account_client::device_id(&host.url).unwrap();
    let mut listener = crate::internet::self_hosted::Listener::online_named(&host, &host_id, "Owned host").await.unwrap();
    for force_relay in [false,true] {
        let mut viewer_connection = crate::internet::self_hosted::join(&viewer, &host_id).await.unwrap();
        let mut host_connection = listener.accept().await.unwrap();
        let result = generated_video(&mut host_connection, &mut viewer_connection, force_relay, 16, 12).await;
        viewer_connection.transport.close().await;
        host_connection.transport.close().await;
        let report = result.unwrap();
        assert_eq!(report["path"]["direct"], !force_relay, "owned loopback ICE selection");
    }
    listener.close().await;
    lab.close().await;
}

/// An explicit, reusable WAN acceptance probe. Both generated peers run in this
/// process: All may choose same-machine host candidates, while Relay proves
/// actual traffic traverses the supplied remote TURN service. It cannot prove
/// two independent NATs can punch through. No desktop, input, audio or service
/// configuration is opened or changed; use two dedicated enrolled test devices.
#[tokio::test(flavor="multi_thread",worker_threads=4)]
#[ignore = "requires two dedicated enrolled devices, ECLIPSE_TEST_SIGNAL_HOST and ECLIPSE_TEST_SIGNAL_VIEWER"]
async fn remote_wss_turn_generated_media_probe() {
    crate::install_crypto_provider();
    #[derive(serde::Deserialize)]
    struct Endpoint { url: String, token_file: PathBuf, ca_file: Option<PathBuf>, #[serde(default)] insecure_skip_verify: bool }
    fn endpoint(var: &str) -> crate::internet::self_hosted::Config {
        let bytes = std::fs::read(std::env::var_os(var).expect("set endpoint JSON path")).unwrap();
        assert!(bytes.len() <= 64 * 1024, "endpoint configuration exceeds limit");
        let configured: Endpoint = serde_json::from_slice(&bytes).expect("endpoint JSON needs url, token_file and optional ca_file");
        let config = crate::internet::self_hosted::Config {
            url: configured.url, token_file: configured.token_file, ca_file: configured.ca_file,
            insecure_skip_verify: configured.insecure_skip_verify,
        };
        config.validate_local().unwrap();
        config
    }
    let host = endpoint("ECLIPSE_TEST_SIGNAL_HOST");
    let viewer = endpoint("ECLIPSE_TEST_SIGNAL_VIEWER");
    let room = crate::internet::account_client::device_id(&host.url).unwrap();
    assert_ne!(crate::internet::account_client::device_id(&viewer.url).as_deref(), Some(room.as_str()));
    let mut listener=crate::internet::self_hosted::Listener::online_named(&host,&room,"Generated acceptance probe").await.unwrap();
    let result=async {
        let listed=crate::internet::self_hosted::directory(&viewer).await.context("query remote authenticated directory")?;
        ensure!(listed.iter().any(|device|device.device==room),"probe room missing from authenticated directory");
        for force_relay in [false,true] {
            let mut viewer_connection=crate::internet::self_hosted::join(&viewer,&room).await.context("join remote probe room")?;
            let mut host_connection=listener.accept().await.context("accept remote probe Session")?;
            let result=generated_video(&mut host_connection,&mut viewer_connection,force_relay,48,24).await;
            viewer_connection.transport.close().await;host_connection.transport.close().await;
            println!("remote WSS+TURN {}",result.with_context(||format!("generated media force_relay={force_relay}"))?);
        }
        Ok::<_,anyhow::Error>(())
    }.await;
    listener.close().await;
    result.unwrap();
}

async fn generated_video(host_connection:&mut crate::internet::Connection,viewer_connection:&mut crate::internet::Connection,
    force_relay:bool,frame_count:u64,minimum_decoded:u64)->anyhow::Result<serde_json::Value> {
    let started=std::time::Instant::now();
    let host_ice=crate::direct_ice::InternetIce::from_servers(host_connection.ice.configuration().ice_servers,true,force_relay)?;
    let viewer_ice=crate::direct_ice::InternetIce::from_servers(viewer_connection.ice.configuration().ice_servers,true,force_relay)?;
    for ice in [&host_ice,&viewer_ice] {
        ensure!(ice.configuration().ice_servers.iter().any(|s|!s.username.is_empty() && !s.credential.is_empty()),
            "connection service did not supply per-session TURN credentials");
    }
    let stats=Arc::new(MediaStats::default());stats.decoder_preference.set(uu_media::DecoderKind::Software)
        .map_err(|_|anyhow::anyhow!("decoder preference already set"))?;
    let mut host=NativePeer::new_direct(&host_ice,None,true).await?;
    let mut viewer=match NativePeer::new_direct(&viewer_ice,Some(stats.clone()),false).await {
        Ok(peer)=>peer,Err(error)=>{host.close().await;return Err(error);},
    };
    let result=async {
        let (frames,mut images)=crate::media::frame_channel();viewer.receiver(frames,stats.clone()).await?;
        let mut sender=host.sender_for_color(Arc::new(AtomicBool::new(false)),VideoCodec::H264,false).await?;
        // Send both descriptions through the actual authenticated WSS routes.
        // Neither description nor its credentials are printed or saved.
        let offer=viewer.description(true).await.context("gather viewer ICE candidates")?;
        viewer_connection.transport.send(serde_json::to_value(offer)?).await.context("send offer over WSS")?;
        host.remote_direct(serde_json::from_value(host_connection.transport.receive().await.context("receive offer over WSS")?)?).await?;
        let answer=host.description(false).await.context("gather host ICE candidates")?;
        host_connection.transport.send(serde_json::to_value(answer)?).await.context("send answer over WSS")?;
        viewer.remote_direct(serde_json::from_value(viewer_connection.transport.receive().await.context("receive answer over WSS")?)?).await?;
        tokio::try_join!(host.connected(),viewer.connected()).context("establish generated-media ICE path")?;
        let path=viewer.direct_path().await?;
        if force_relay {
            ensure!(path["direct"]==false && path["local_type"]=="relay" && path["remote_type"]=="relay",
                "forced TURN did not select a relay pair: {path}");
        }
        let mut encoder=uu_media::H264Encoder::with_frame_rate(300,60)?;
        for index in 0..frame_count {
            let frame=RawFrame::new_i420(64,64,vec![128;64*64*3/2],Timestamp(index*16_666));
            for encoded in encoder.encode(&frame)? {sender.frame(&encoded).await?;}
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        timeout(Duration::from_secs(8),async {
            while stats.decoded_total.load(Ordering::Acquire)<minimum_decoded {
                while images.try_recv_image().is_ok(){}
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.context("generated video did not reach the decode threshold")?;
        ensure!(stats.errors.load(Ordering::Acquire)==0,"generated TURN video decode errors");
        Ok::<_,anyhow::Error>(serde_json::json!({"force_relay":force_relay,"decoded":stats.decoded_total.load(Ordering::Acquire),
            "decode_errors":stats.errors.load(Ordering::Acquire),"elapsed_ms":started.elapsed().as_millis(),"path":path}))
    }.await;
    host.close().await;viewer.close().await;
    result
}
