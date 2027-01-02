use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use shared_crypto::{Signer, SigningKey, offline_kit as kit_envelope};
use shared_proto::AgentId;

use super::super::tests::{Held, document, kit, read_program, sealed};
use super::*;
use crate::deadline::{Clock, IssueMark};

const AGENT: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
const OWNER: &str = "owner-7c1d";
const LATER_KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91";

struct At(AtomicU64);

impl Clock for At {
    fn now_unix(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Serves `held`, or fails, and notes whether the store already held a kit when it was asked.
struct FakeFetcher {
    held: Held,
    fails: bool,
    store: Arc<KitStore>,
    clock: Arc<At>,
    /// The time the clock reads once a fetch is done; 0 leaves it.
    done_at: AtomicU64,
    kit_held_when_asked: Mutex<Vec<bool>>,
}

impl KitFetcher for FakeFetcher {
    fn fetch<'a>(&'a self, _kit: &'a OfflineKit) -> Fetching<'a> {
        Box::pin(async move {
            let held = matches!(self.store.held(), Ok(Some(_)));
            self.kit_held_when_asked.lock().unwrap().push(held);
            if self.fails {
                return Err(KitFetchError("the server is gone".into()));
            }
            let done_at = self.done_at.load(Ordering::SeqCst);
            if done_at != 0 {
                self.clock.0.store(done_at, Ordering::SeqCst);
            }
            Ok(Box::new(self.held.clone()) as Box<dyn KitSources>)
        })
    }
}

struct Fixture {
    dir: tempfile::TempDir,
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
    let clock = Arc::new(At(AtomicU64::new(1_500)));
    let store = KitStore::open_in(
        dir.path(),
        AGENT,
        key.public_key(),
        marks,
        Arc::<At>::clone(&clock),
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
        clock,
        done_at: AtomicU64::new(0),
        kit_held_when_asked: Mutex::default(),
    });
    let receiver = Receiver {
        owner_id: OWNER.to_owned(),
        preset: "personal".to_owned(),
        store,
        fetcher: Arc::<FakeFetcher>::clone(&fetcher),
    };
    Fixture {
        dir,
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
    assert_eq!(fx.fetches().len(), 1, "a stale kit fetches nothing");
    // The held kit delivered again is not stale.
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::Accepted);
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
    assert!(fx.fetches().is_empty());
}

#[tokio::test]
async fn an_agent_whose_preset_takes_no_kit_fetches_nothing() {
    let mut fx = fixture(false);
    fx.receiver.preset = "shared".to_owned();
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::PresetTakesNoKit);
    assert_eq!(fx.held_id(), None);
    assert!(fx.fetches().is_empty());
}

/// A later kit than `fx.good`, otherwise the same.
fn later(fx: &Fixture) -> OfflineKit {
    OfflineKit {
        kit_id: LATER_KIT.to_owned(),
        issued_at: 1_001,
        ..fx.good.clone()
    }
}

/// Has `fx.good` accepted and one run of it counted.
async fn hold_the_good_kit_with_one_run(fx: &Fixture) {
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::Accepted);
    fx.receiver.store.begin_run().unwrap();
}

/// The held kit's ID and counted runs.
fn held_with_runs(fx: &Fixture) -> (String, u32) {
    let held = fx.receiver.store.held().unwrap().unwrap();
    (held.kit().kit().kit_id.clone(), held.runs_used())
}

#[tokio::test]
async fn a_later_kit_replaces_the_held_one_with_no_run_counted() {
    let fx = fixture(false);
    hold_the_good_kit_with_one_run(&fx).await;
    let outcome = fx.answer(fx.offer(&later(&fx))).await;
    assert_eq!(outcome, OfflineKitOutcome::Accepted);
    assert_eq!(held_with_runs(&fx), (LATER_KIT.to_owned(), 0));
}

#[tokio::test]
async fn a_refused_later_kit_leaves_the_held_one_and_its_count() {
    let fx = fixture(false);
    hold_the_good_kit_with_one_run(&fx).await;
    let bad_token = KitOffer {
        offline_token: None,
        ..fx.offer(&later(&fx))
    };
    let outcome = fx.answer(bad_token).await;
    assert_eq!(outcome, OfflineKitOutcome::TokenRefused);
    let not_mine = OfflineKit {
        operator_id: "someone-else".to_owned(),
        ..later(&fx)
    };
    let outcome = fx.answer(fx.offer(&not_mine)).await;
    assert_eq!(outcome, OfflineKitOutcome::OperatorNotAllowed);
    assert_eq!(held_with_runs(&fx), (fx.good.kit_id.clone(), 1));
}

#[tokio::test]
async fn a_kit_that_expires_during_the_fetch_is_refused_and_the_held_one_stays() {
    let fx = fixture(false);
    hold_the_good_kit_with_one_run(&fx).await;
    let short = OfflineKit {
        expires_at: 1_600,
        ..later(&fx)
    };
    fx.fetcher.done_at.store(1_600, Ordering::SeqCst);
    let outcome = fx.answer(fx.offer(&short)).await;
    assert_eq!(outcome, OfflineKitOutcome::Expired);
    assert_eq!(fx.fetches().len(), 2, "the kit was alive when it arrived");
    assert_eq!(held_with_runs(&fx), (fx.good.kit_id.clone(), 1));
}

#[tokio::test]
async fn the_gate_s_reasons_reach_the_answer() {
    let fx = fixture(false);
    let elsewhere = OfflineKit {
        agent_id: AgentId("another-agent".to_owned()),
        ..fx.good.clone()
    };
    let outcome = fx.answer(fx.offer(&elsewhere)).await;
    assert_eq!(outcome, OfflineKitOutcome::NotForThisAgent);
    let mut envelope = sealed(&fx.key, &fx.good);
    envelope[0] = 2;
    let newer = KitOffer {
        kit: Some(STANDARD.encode(envelope)),
        ..fx.offer(&fx.good)
    };
    let outcome = fx.answer(newer).await;
    assert_eq!(outcome, OfflineKitOutcome::UnsupportedVersion);
}

#[tokio::test]
async fn a_store_that_does_not_read_back_answers_store_failed() {
    let fx = fixture(false);
    let file = fx.dir.path().join(format!("{AGENT}.offline-kit.v1.json"));
    std::fs::write(&file, b"not a store").unwrap();
    let outcome = fx.answer(fx.offer(&fx.good)).await;
    assert_eq!(outcome, OfflineKitOutcome::StoreFailed);
    assert_eq!(std::fs::read(&file).unwrap(), b"not a store");
}
