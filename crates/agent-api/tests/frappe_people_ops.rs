//! The people/credential half of the Frappe Helpdesk connector (`frappe_helpdesk@1.32`).
//!
//! The IT-service-desk demo asks the agent to resolve a person, create a new hire, disable a leaver and send a
//! password-reset email — all against the same Helpdesk site that stores the tickets. Those operations are new
//! in 1.32 and this test pins the shipped definition: the catalogue entry `party.update{disable}` exists with
//! the contract the template relies on, the seed validates against that catalogue, and every fixture the seed
//! carries replays through the mapping engine.
use agent_api::connectors::model::SideEffect;
use agent_api::connectors::opkey::op_key;
use agent_api::connectors::replay;
use agent_api::connectors::tenant_templates::{def_of, op_defs};
use agent_api::connectors::validate::validate_template;
use agent_model::kinds::catalog::IdentityLevel;

use std::path::PathBuf;

use agent_api::connectors::model::SideEffect;
use agent_api::connectors::opkey::op_key;
use agent_api::connectors::replay;
use agent_api::connectors::tenant_templates::{def_of, op_defs};
use agent_api::connectors::validate::validate_template;
use agent_model::kinds::catalog::IdentityLevel;

fn seed() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("seed/connectors/frappe_helpdesk/template.json")
}

#[test]
fn the_seed_is_1_32_and_carries_the_people_ops() {
    let t = replay::load(&seed()).expect("the seed parses");
    assert_eq!(t.version, "1.32");
    let keys: Vec<String> = t.ops.iter().map(|o| op_key(&o.op_ref())).collect();
    for key in [
        "party.list",
        "party.read",
        "party.create",
        "party.update{disable}",
        "credential.reset",
    ] {
        assert!(keys.iter().any(|k| k == key), "{key} missing from 1.32");
    }
}

#[test]
fn the_catalogue_entry_party_update_disable_is_irreversible_and_verified() {
    let t = replay::load(&seed()).expect("the seed parses");
    let o = t
        .ops
        .iter()
        .find(|o| op_key(&o.op_ref()) == "party.update{disable}")
        .expect("party.update{disable}");
    let d = def_of(op_defs(), &o.op_ref()).expect("party.update{disable} is in the catalogue");
    assert_eq!(d.side_effect, SideEffect::X, "disabling an account is X");
    assert_eq!(d.identity_level, IdentityLevel::Verified, "a verified conversation may run it");
    assert_eq!(d.input_fields, vec!["party_id".to_owned()]);
    assert_eq!(d.output_fields, vec!["status".to_owned()]);
    assert_eq!(o.side_effect, SideEffect::X, "the template agrees with the catalogue");
    assert_eq!(o.verify_read.as_deref(), Some("party.read"), "an X write is read back");
}

#[test]
fn the_seed_validates_against_the_catalogue() {
    let t = replay::load(&seed()).expect("the seed parses");
    let issues = validate_template(&t, op_defs());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn every_fixture_the_seed_carries_replays() {
    let report = replay::replay(&seed()).expect("the seed replays");
    assert!(report.passed(), "{:?}", report.failures);
    assert!(report.replayed > 0, "the corpus records fixtures");
}
