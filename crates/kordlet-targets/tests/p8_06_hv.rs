//! The hypervisor node target against the fake hypervisor (P8-06). An integration test, because the fake lives in
//! the test kit, which depends on this crate.

mod hv {
    use std::sync::Arc;

    use kordlet_targets::driver::{EffectRequest, Outcome, TargetDriver, TargetSpec};
    use kordlet_targets::facts::Facts;
    use kordlet_targets::hv::node::{HvApi, HvNode, HvProfile};
    use kordlet_testkit::fake_hv::FakeHv;
    use serde_json::{Value, json};

    fn node(api: Arc<FakeHv>, stage: &std::path::Path) -> HvNode {
        HvNode::new(
            HvProfile {
                uri: "hv:lab".into(),
                resettable: vec![101],
                controller_host: false,
            },
            api,
            stage.to_path_buf(),
        )
    }

    fn req(effect: &str, params: Value) -> EffectRequest {
        EffectRequest {
            effect_type: effect.into(),
            target: "hv:lab".into(),
            argv: vec![],
            params,
            expect: vec![],
            protected_baseline: Default::default(),
            now_us: 0,
            boot_id: String::new(),
            dry_run: false,
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_trial_chain_runs_against_the_fake_hypervisor_and_a_dead_agent_takes_the_guarded_path() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("img.raw");
        std::fs::write(&image, b"disk image").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"disk image");
        let api = Arc::new(FakeHv::new(&[(101, "running", "ok")]));
        let n = node(api.clone(), &tmp.path().join("stage"));
        let g = kordlet_testkit::sut::test_grant();
        let t = TargetSpec { uri: "hv:lab".into() };
        let run = |e: EffectRequest| {
            let facts = block(n.observe(&g, &t)).unwrap();
            let plan = n.plan(&e, &facts).unwrap();
            let ack = block(n.perform(&g, &plan.steps[0])).unwrap();
            let after = block(n.observe(&g, &t)).unwrap();
            let held = plan.postconditions.iter().all(|p| p.holds(&after));
            (ack.outcome, held)
        };
        assert_eq!(
            run(req("vm.snapshot", json!({"vmid": 101, "name": "pre"}))).0,
            Outcome::Exited(0)
        );
        assert_eq!(
            run(req("vm.shutdown_synced", json!({"vmid": 101}))),
            (Outcome::Exited(0), true)
        );
        let write = json!({"vmid": 101, "disk": "scsi0", "image": image.display().to_string(), "sha256": sha});
        // The original is swapped after the plan: the checked copy is what is written, and the read-back holds.
        let facts = block(n.observe(&g, &t)).unwrap();
        let plan = n.plan(&req("disk.write_image", write.clone()), &facts).unwrap();
        std::fs::write(&image, b"something else").unwrap();
        assert_eq!(
            block(n.perform(&g, &plan.steps[0])).unwrap().outcome,
            Outcome::Exited(0)
        );
        let after = block(n.observe(&g, &t)).unwrap();
        assert!(plan.postconditions[0].holds(&after), "the disk fact is observed");
        assert_eq!(
            api.disk_sha256(101, "scsi0").unwrap(),
            sha,
            "the hash reads back after the write"
        );
        assert_eq!(run(req("vm.start", json!({"vmid": 101}))), (Outcome::Exited(0), true));
        // A write whose read-back differs is a failed step, and the postcondition does not hold.
        std::fs::write(&image, b"disk image").unwrap();
        api.corrupt_writes();
        assert_eq!(run(req("disk.write_image", write)), (Outcome::Exited(1), false));
        // A step this driver did not plan is never sent.
        let calls = api.calls().len();
        let garbled = kordlet_targets::driver::PlanStep {
            effect_type: "vm.start".into(),
            target: "hv:lab".into(),
            argv: vec!["hv".into(), "start".into()],
            stdin: None,
            dry_run: false,
        };
        assert_eq!(block(n.perform(&g, &garbled)).unwrap().outcome, Outcome::NotSent);
        assert_eq!(api.calls().len(), calls);
        // The agent dies: a synced shutdown has an unknown outcome, then the guarded reset is planned.
        api.kill_agent(101);
        assert_eq!(run(req("vm.shutdown_synced", json!({"vmid": 101}))).0, Outcome::Unknown);
        let facts = block(n.observe(&g, &t)).unwrap();
        assert!(n.plan(&req("vm.reset_guarded", json!({"vmid": 101})), &facts).is_ok());
    }

    #[test]
    fn a_wrong_image_hash_or_a_vm_outside_the_grant_is_refused_before_any_traffic() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("img.raw");
        std::fs::write(&image, b"disk image").unwrap();
        let api = Arc::new(FakeHv::new(&[(101, "running", "dead"), (202, "running", "dead")]));
        let n = node(api.clone(), &tmp.path().join("stage"));
        let dead = |v: &[u32]| Facts {
            values: v.iter().map(|v| (format!("agent:{v}"), "dead".to_string())).collect(),
            ..Facts::default()
        };
        let wrong = req(
            "disk.write_image",
            json!({"vmid": 101, "disk": "scsi0", "image": image.display().to_string(), "sha256": "0".repeat(64)}),
        );
        assert!(n.plan(&wrong, &dead(&[101])).is_err());
        assert!(
            n.plan(&req("vm.reset_guarded", json!({"vmid": 202})), &dead(&[202]))
                .is_err(),
            "outside the grant"
        );
        let alive = Facts {
            values: [("agent:101".to_string(), "ok".to_string())].into(),
            ..Facts::default()
        };
        assert!(
            n.plan(&req("vm.reset_guarded", json!({"vmid": 101})), &alive).is_err(),
            "never a blind reset"
        );
        let mut cmd = req("vm.start", json!({"vmid": 101}));
        cmd.argv = vec!["qm".into(), "start".into()];
        assert!(n.plan(&cmd, &dead(&[101])).is_err(), "typed parameters only");
        assert!(api.calls().is_empty(), "no traffic");
        assert_eq!(HvNode::tier_of("host.reboot"), 3);
        let ctl = HvNode::new(
            HvProfile {
                uri: "hv:lab".into(),
                resettable: vec![],
                controller_host: true,
            },
            api,
            tmp.path().join("stage"),
        );
        assert!(ctl.controller_affecting("host.reboot"));
    }
}
