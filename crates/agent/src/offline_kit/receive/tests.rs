use std::sync::Mutex;

use shared_crypto::{Signer, SigningKey, offline_kit as kit_envelope};
use shared_proto::AgentId;

use super::super::tests::{Held, document, kit, read_program, sealed};
use super::*;
use crate::deadline::{Clock, IssueMark};

const AGENT: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
const OWNER: &str = "owner-7c1d";
const LATER_KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91";

struct At(u64);

impl Clock for At {
    fn now_unix(&self) -> u64 {
        self.0
    }
}

/// Serves `held`, or fails, and notes whether the store already held a kit when it was asked.
struct FakeFetcher {
    held: Held,
    fails: bool,
    store: Arc<KitStore>,
    kit_held_when_asked: Mutex<Vec<bool>>,
}

impl KitFetcher for FakeFetcher {
    fn fetch<'a>(&'a self, _kit: &'a OfflineKit) -> Fetching<'a> {
        Box::pin(async move {
            let held = self.store.held().unwrap().is_some();
            self.kit_held_when_asked.lock().unwrap().push(held);
            if self.fails {
                return Err(KitFetchError("the server is gone".into()));
            }
            Ok(Box::new(self.held.clone()) as Box<dyn KitSources>)
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    key: SigningKey,
    fetcher: Arc<FakeFetcher>,
    receiver: Receiver,
    /// A kit whose one procedure the fetcher serves, issued at 1000 and expiring at 2000.
    good: OfflineKit,
}

/// An agent at time 1500 whose fetcher fails when `fails`.
fn fixture(fails: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let key = SigningKey::generate().unwrap();
    let marks = IssueMark::open_in(dir.path(), AGENT).unwrap();
    let store = KitStore::open_in(
        dir.path(),
        AGENT,
        key.public_key(),
        marks,
        Arc::new(At(1_500)),
    );
    let store = Arc::new(store.unwrap());
    let mut held = Held::default();
    let digest = held.put(document(Some(&read_program())));
    let good = OfflineKit {
        agent_id: AgentId(AGENT.to_owned()),
        ..kit(vec![digest])
    };
    let fetcher = Arc::new(FakeFetcher {
        held,
        fails,
        store: Arc::clone(&store),
        kit_held_when_asked: Mutex::default(),
    });
    let receiver = Receiver {
        trusted_key: key.public_key(),
        agent_id: AGENT.to_owned(),
        owner_id: OWNER.to_owned(),
        preset: "personal".to_owned(),
        store,
        fetcher: Arc::<FakeFetcher>::clone(&fetcher),
    };
    Fixture {
        _dir: dir,
        key,
        fetcher,
        receiver,
        good,
    }
}

fn token_of(key: &SigningKey, token: &OfflineToken) -> String {
    STANDARD.encode(token_envelope::seal(key, &token.encode().unwrap()).unwrap())
}

impl Fixture {
    /// `kit` with its own token, both signed by the server.
    fn offer(&self, kit: &OfflineKit) -> KitOffer {
        KitOffer {
            kit_id: kit.kit_id.clone(),
            kit: Some(STANDARD.encode(sealed(&self.key, kit))),
            offline_token: Some(token_of(&self.key, &OfflineToken::for_kit(kit))),
        }
    }

    async fn answer(&self, offer: KitOffer) -> OfflineKitOutcome {
        self.receiver.offer(offer).await
    }

    fn held_id(&self) -> Option<String> {
        let held = self.receiver.store.held().unwrap();
        held.map(|held| held.kit().kit().kit_id.clone())
    }

    fn fetches(&self) -> Vec<bool> {
        self.fetcher.kit_held_when_asked.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_good_kit_is_held_only_after_its_documents_were_fetched() {
    let fx = fixture(false);
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::Accepted);
    assert_eq!(fx.fetches(), [false], "nothing was held during the fetch");
    assert_eq!(fx.held_id(), Some(fx.good.kit_id.clone()));
}

#[tokio::test]
async fn a_kit_that_does_not_open_is_refused_before_any_fetch() {
    let fx = fixture(false);
    let other = SigningKey::generate().unwrap();
    let cases = [
        (None, OfflineKitOutcome::Malformed),
        (Some("%".to_owned()), OfflineKitOutcome::Malformed),
        (
            Some(STANDARD.encode(sealed(&other, &fx.good))),
            OfflineKitOutcome::UnknownKey,
        ),
        (
            // Signed by the server, as a token and not as a kit.
            Some(
                STANDARD.encode(token_envelope::seal(&fx.key, &fx.good.encode().unwrap()).unwrap()),
            ),
            OfflineKitOutcome::BadSignature,
        ),
    ];
    for (kit, want) in cases {
        let offer = KitOffer {
            kit,
            ..fx.offer(&fx.good)
        };
        assert_eq!(fx.answer(offer).await, want);
    }
    let renamed = KitOffer {
        kit_id: LATER_KIT.to_owned(),
        ..fx.offer(&fx.good)
    };
    assert_eq!(fx.answer(renamed).await, OfflineKitOutcome::Malformed);
    assert!(fx.fetches().is_empty());
    assert_eq!(fx.held_id(), None);
}

#[tokio::test]
async fn a_token_that_is_not_the_kit_s_refuses_the_kit() {
    let fx = fixture(false);
    let own = OfflineToken::for_kit(&fx.good);
    let changed = |change: fn(&mut OfflineToken)| {
        let mut token = own.clone();
        change(&mut token);
        Some(token_of(&fx.key, &token))
    };
    let as_kit = kit_envelope::seal(&fx.key, &own.encode().unwrap()).unwrap();
    let tokens = [
        None,
        Some("%".to_owned()),
        Some(token_of(&SigningKey::generate().unwrap(), &own)),
        Some(STANDARD.encode(as_kit)),
        changed(|t| t.kit_id = LATER_KIT.to_owned()),
        changed(|t| t.agent_id.0 = "another-agent".to_owned()),
        changed(|t| t.operator_id = "someone-else".to_owned()),
        changed(|t| t.expires_at += 1),
    ];
    for offline_token in tokens {
        let offer = KitOffer {
            offline_token,
            ..fx.offer(&fx.good)
        };
        assert_eq!(fx.answer(offer).await, OfflineKitOutcome::TokenRefused);
    }
    assert!(fx.fetches().is_empty());
    assert_eq!(fx.held_id(), None);
}

#[tokio::test]
async fn an_expired_kit_is_refused_before_any_fetch() {
    let fx = fixture(false);
    let expired = OfflineKit {
        expires_at: 1_500,
        ..fx.good.clone()
    };
    let outcome = fx.answer(fx.offer(&expired)).await;
    assert_eq!(outcome, OfflineKitOutcome::Expired);
    assert!(fx.fetches().is_empty());
    assert_eq!(fx.held_id(), None);
}

#[tokio::test]
async fn a_kit_not_later_than_the_held_one_is_refused_and_the_held_one_stays() {
    let fx = fixture(false);
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::Accepted);
    let same_second = OfflineKit {
        kit_id: LATER_KIT.to_owned(),
        ..fx.good.clone()
    };
    let outcome = fx.answer(fx.offer(&same_second)).await;
    assert_eq!(outcome, OfflineKitOutcome::Stale);
    assert_eq!(fx.held_id(), Some(fx.good.kit_id.clone()));
}

#[tokio::test]
async fn a_kit_whose_documents_cannot_be_had_is_refused_and_not_held() {
    let unreachable = fixture(true);
    let outcome = unreachable
        .answer(unreachable.offer(&unreachable.good))
        .await;
    assert_eq!(outcome, OfflineKitOutcome::DocumentUnavailable);
    assert_eq!(unreachable.held_id(), None);

    // The fetch succeeds, but one listed document is not among what it brought.
    let fx = fixture(false);
    let mut short = fx.good.clone();
    short.document_hashes.push([0xff; 32]);
    let outcome = fx.answer(fx.offer(&short)).await;
    assert_eq!(outcome, OfflineKitOutcome::DocumentUnavailable);
    assert_eq!(fx.held_id(), None);
}

#[tokio::test]
async fn a_kit_the_judgement_refuses_is_not_held() {
    let fx = fixture(false);
    let not_mine = OfflineKit {
        operator_id: "someone-else".to_owned(),
        ..fx.good.clone()
    };
    let outcome = fx.answer(fx.offer(&not_mine)).await;
    assert_eq!(outcome, OfflineKitOutcome::OperatorNotAllowed);
    assert_eq!(fx.held_id(), None);
}
