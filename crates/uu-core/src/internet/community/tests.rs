use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};

fn identity() -> (Ed25519KeyPair, Inbox) {
    let signing = Ed25519KeyPair::from_seed_unchecked(&random::<32>()).unwrap();
    let inbox = signing.public_key().as_ref().try_into().unwrap();
    (signing, inbox)
}

fn registration(signing: &Ed25519KeyPair, inbox: Inbox, cookie: Token) -> Datagram {
    let proof = signing.sign(&super::super::proof_message(REGISTER_DOMAIN, &cookie));
    Datagram::Register {
        inbox,
        cookie,
        proof: proof.as_ref().try_into().unwrap(),
    }
}

#[test]
fn leases_require_both_address_validation_and_possession_of_the_inbox_key() {
    let state = Arc::new(State::new(1, 128 * 1024));
    let endpoint = SocketAddr::from(([192, 0, 2, 1], 12345));
    let other = SocketAddr::from(([192, 0, 2, 1], 12346));
    let now = Instant::now();
    let (owned, inbox) = identity();
    let (spoof, another) = identity();
    let hello = Datagram::Renew {
        inbox,
        lease: [0; 16],
    };
    let Some(Datagram::Challenge(cookie)) = state.registration(endpoint, hello, now) else {
        panic!()
    };
    assert!(state.online.lock().unwrap().is_empty());
    assert!(state
        .registration(other, registration(&owned, inbox, cookie), now)
        .is_none());
    assert!(state
        .registration(endpoint, registration(&spoof, inbox, cookie), now)
        .is_none());
    let Some(Datagram::Registered(lease)) =
        state.registration(endpoint, registration(&owned, inbox, cookie), now)
    else {
        panic!()
    };
    let renew = Datagram::Renew { inbox, lease };
    assert_eq!(
        state.registration(endpoint, renew, now),
        Some(Datagram::Registered(lease))
    );
    assert!(matches!(
        state.registration(other, renew, now),
        Some(Datagram::Challenge(_))
    ));
    assert_eq!(state.online.lock().unwrap()[&inbox].endpoint, endpoint);
    let new_cookie = state.cookie(other, another, 0);
    assert!(state
        .registration(other, registration(&spoof, another, new_cookie), now)
        .is_none());
    assert!(state
        .registration(
            endpoint,
            registration(&owned, inbox, cookie),
            now + Duration::from_secs(31)
        )
        .is_none());
    assert!(matches!(
        state.registration(endpoint, renew, now + LEASE),
        Some(Datagram::Challenge(_))
    ));
}

#[test]
fn valid_datagrams_reject_truncation_and_trailing_bytes() {
    for request in [
        Datagram::Renew {
            inbox: random(),
            lease: random(),
        },
        Datagram::Register {
            inbox: random(),
            cookie: random(),
            proof: random(),
        },
        Datagram::Challenge(random()),
        Datagram::Registered(random()),
        Datagram::Ring {
            lease: random(),
            ticket: random(),
        },
    ] {
        let mut bytes = request.bytes();
        assert_eq!(Datagram::parse(&bytes), Some(request));
        assert_eq!(Datagram::parse(&bytes[..bytes.len() - 1]), None);
        bytes.push(0);
        assert_eq!(Datagram::parse(&bytes), None);
        bytes.pop();
        bytes[..4].copy_from_slice(b"ECR\x01");
        assert_eq!(Datagram::parse(&bytes), None);
    }
}
