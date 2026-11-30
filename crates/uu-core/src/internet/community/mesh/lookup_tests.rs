//! Fixed routing tables isolate iterative forwarding from maintenance gossip.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::UdpSocket;

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Node {
    mesh: Arc<Mesh>,
    endpoint: quinn::Endpoint,
}
impl Node {
    async fn new(dir: PathBuf) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let id = Identity::open(&dir).unwrap();
        let point = id.point(socket.local_addr().unwrap()).unwrap();
        let (endpoint, _, _) = quic::listener(socket, id.tls().unwrap()).unwrap();
        let table = Table::new(routing::node_key(&point));
        Self {
            mesh: Arc::new(Mesh {
                identity: id,
                public: point.clone(),
                anchors: vec![point],
                peers: Mutex::new(Peers {
                    table,
                    candidates: VecDeque::new(),
                }),
            }),
            endpoint,
        }
    }

    fn serve(&self, legacy: bool, old_calls: Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
        let ep = self.endpoint.clone();
        let mesh = self.mesh.clone();
        tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(mut wire) = quic::Stream::accept(ep.clone(), incoming).await else {
                    continue;
                };
                let decoded: Result<Query> = signal::read_control(&mut wire, MAX_DISCOVERY).await;
                let target = match decoded {
                    Ok(Query::FindNode(find)) if !legacy => Some(find.parameters().unwrap()),
                    Ok(Query::Discover(_)) => {
                        old_calls.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                    _ => continue,
                };
                let reply = mesh
                    .describe(wire.remote(), None, target.map(|(key, _)| key))
                    .unwrap();
                if let Some((target, nonce)) = target {
                    let _ = server::finish_control(
                        &mut wire,
                        &FindReply::create(
                            &mesh.identity,
                            target,
                            nonce,
                            reply,
                            unix_now().unwrap(),
                        )
                        .unwrap(),
                    )
                    .await;
                } else {
                    let _ = server::finish_control(&mut wire, &reply).await;
                }
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_seeds_converge_over_twelve_edges_and_a_legacy_v2_hop() {
    crate::install_crypto_provider();
    let root = Temp(std::env::temp_dir().join(format!("eclipse-xor-{}", uuid::Uuid::new_v4())));
    let mut nodes = Vec::new();
    for i in 0..13 {
        nodes.push(Node::new(root.0.join(format!("node-{i}"))).await);
    }
    let target = routing::rendezvous_target(&[37u8; 32], &[29u8; 32]);
    nodes.sort_by_cached_key(|n| routing::distance(&target, &routing::node_key(&n.mesh.public)));
    let legacy_calls = Arc::new(AtomicUsize::new(0));
    let mut servers = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let mut peers = node.mesh.peers.lock().unwrap();
        for neighbor in [
            i.checked_sub(1),
            i.checked_add(1).filter(|v| *v < nodes.len()),
        ]
        .into_iter()
        .flatten()
        {
            peers
                .table
                .confirmed(nodes[neighbor].mesh.advertisement().unwrap());
        }
        drop(peers);
        servers.push(node.serve(i == 3, legacy_calls.clone()));
    }
    let seed1 = nodes.first().unwrap().mesh.public.clone();
    let seed2 = nodes.last().unwrap().mesh.public.clone();
    let host_cache = root.0.join("host");
    std::fs::create_dir(&host_cache).unwrap();
    let host = discovery::find_nodes(vec![seed1], Some(&host_cache), target).await;
    let viewer = discovery::find_nodes(vec![seed2], None, target).await;
    let mut expected = nodes
        .iter()
        .map(|n| n.mesh.public.clone())
        .collect::<Vec<_>>();
    expected.sort_by_cached_key(|p| routing::distance(&target, &routing::node_key(p)));
    expected.truncate(routing::K);
    assert_eq!(host, expected);
    assert_eq!(viewer, expected);
    assert_eq!(legacy_calls.load(Ordering::Relaxed), 2);
    assert_eq!(discovery::remembered(&host_cache).len(), routing::K);
    let probes = super::super::probe_routing(&nodes[0].mesh.public)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(probes, vec![nodes[1].mesh.public.clone()]);
    assert!(super::super::probe_routing(&nodes[3].mesh.public)
        .await
        .unwrap()
        .is_none());
    for n in nodes {
        n.endpoint.close(0u32.into(), b"fixture finished");
    }
    for s in servers {
        s.await.unwrap();
    }
}

#[tokio::test]
async fn find_node_withholds_unconfirmed_and_expired_reverse_announcements() {
    crate::install_crypto_provider();
    let root =
        Temp(std::env::temp_dir().join(format!("eclipse-xor-reverse-{}", uuid::Uuid::new_v4())));
    let node = Node::new(root.0.join("receiver")).await;
    let origin = Node::new(root.0.join("origin")).await;
    let advertised = origin.mesh.advertisement().unwrap();
    let requester = origin.mesh.public.address;
    let target = routing::node_key(&origin.mesh.public);
    let other_caller = "127.0.0.1:1".parse().unwrap();

    let mismatch = node
        .mesh
        .describe(other_caller, Some(advertised.clone()), Some(target))
        .unwrap();
    assert!(mismatch.neighbors.is_empty());
    assert!(node.mesh.peers.lock().unwrap().candidates.is_empty());
    let first = node
        .mesh
        .describe(requester, Some(advertised.clone()), Some(target))
        .unwrap();
    assert!(first.neighbors.is_empty());
    assert_eq!(node.mesh.peers.lock().unwrap().candidates.len(), 1);
    let pending = node
        .mesh
        .describe(other_caller, None, Some(target))
        .unwrap();
    assert!(pending.neighbors.is_empty());
    {
        let mut peers = node.mesh.peers.lock().unwrap();
        peers.table.confirmed(advertised.clone());
    }
    let verified = node
        .mesh
        .describe(other_caller, None, Some(target))
        .unwrap();
    assert_eq!(verified.neighbors.len(), 1);
    assert_eq!(verified.neighbors[0].point, origin.mesh.public);
    node.mesh
        .peers
        .lock()
        .unwrap()
        .table
        .expire(advertised.expires);
    assert!(node
        .mesh
        .describe(other_caller, None, Some(target))
        .unwrap()
        .neighbors
        .is_empty());
    node.endpoint.close(0u32.into(), b"finished");
    origin.endpoint.close(0u32.into(), b"finished");
}

#[tokio::test]
async fn a_removed_private_bootstrap_scope_cannot_be_reexported_or_dialed_from_cache() {
    crate::install_crypto_provider();
    let root =
        Temp(std::env::temp_dir().join(format!("community-cache-scope-{}", uuid::Uuid::new_v4())));
    let node = Node::new(root.0.join("old-root")).await;
    let private = node.mesh.public.clone();
    let cache = root.0.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    discovery::remember(&cache, std::slice::from_ref(&private)).unwrap();
    assert_eq!(
        super::super::contact_hints(&cache, std::slice::from_ref(&private)),
        vec![private.clone()]
    );
    assert!(super::super::contact_hints(&cache, &[]).is_empty());
    assert!(discovery::find_nodes(vec![], Some(&cache), [4; 32])
        .await
        .is_empty());

    let id = Identity::open(&root.0.join("new-identity")).unwrap();
    // Only render hints here; the synthetic public endpoint is never contacted.
    let global = id.point("8.8.8.8:42300".parse().unwrap()).unwrap();
    discovery::remember(&cache, std::slice::from_ref(&global)).unwrap();
    assert_eq!(
        super::super::contact_hints(&cache, &[]),
        vec![global.clone()]
    );
    assert_eq!(
        super::super::contact_hints(&cache, std::slice::from_ref(&global)),
        vec![global]
    );
    node.endpoint.close(0u32.into(), b"finished");
}
