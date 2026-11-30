use super::*;

#[tokio::test]
async fn unsegmented_upload_survives_a_wan_that_drops_gso_batches() {
    let mut outbound = Hysteria2Outbound::new("127.0.0.1", 9443, "fixture", None).unwrap();
    outbound.skip_cert_verify = true;
    for segmentation_offload in [true, false] {
        let rejected = Arc::new(tokio::sync::Notify::new());
        let (server, mut client) = memory_endpoints(Duration::ZERO, Some(rejected.clone()));
        client.set_default_client_config(
            outbound
                .build_client_config("h3", segmentation_offload)
                .await
                .unwrap(),
        );
        let transfer = async {
            let connecting = client
                .connect(server.local_addr().unwrap(), "localhost")
                .unwrap();
            let (peer, conn) = tokio::join!(
                async { server.accept().await.unwrap().await.unwrap() },
                connecting
            );
            let conn = conn.unwrap();
            let payload: Vec<_> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
            let upload = async {
                let mut stream = conn.open_uni().await.unwrap();
                stream.write_all(&payload).await.unwrap();
                stream.finish().unwrap();
            };
            let receive = async {
                let mut stream = peer.accept_uni().await.unwrap();
                assert_eq!(stream.read_to_end(payload.len()).await.unwrap(), payload);
            };
            tokio::join!(upload, receive);
        };
        let dropped_batch = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                _ = rejected.notified() => true,
                _ = transfer => false,
            }
        })
        .await
        .expect("neither a rejected batch nor a complete upload");
        assert_eq!(dropped_batch, segmentation_offload);
    }
}
