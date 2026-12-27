use dofigen_lib::*;
use pretty_assertions_sorted::assert_eq_sorted;
#[rustfmt::skip]
const SIGNAL_NAMES: [&str; 31] = [
    "ABRT", "ALRM", "BUS", "CHLD", "CONT", "FPE", "HUP", "ILL", "INT", "IO", "KILL", "PIPE",
    "PROF", "PWR", "QUIT", "SEGV", "STKFLT", "STOP", "SYS", "TERM", "TRAP", "TSTP", "TTIN",
    "TTOU", "URG", "USR1", "USR2", "VTALRM", "WINCH", "XCPU", "XFSZ",
];
fn parse(input: &str) -> Dofigen {
    DofigenContext::new().parse_from_string(input).unwrap()
}
#[cfg(any(feature = "json_schema", feature = "parse"))]
fn stage_with(stop_signal: StopSignal) -> Dofigen {
    Dofigen {
        stage: Stage {
            stop_signal: Some(stop_signal),
            ..Default::default()
        },
        ..Default::default()
    }
}
#[test]
fn signal_names_accept_config_spellings_and_aliases() {
    for name in SIGNAL_NAMES {
        let lower = name.to_ascii_lowercase();
        let rendered = format!("SIG{name}");
        for input in [lower.clone(), rendered.clone(), format!("sig{lower}")] {
            let signal: StopSignal = input.parse().unwrap();
            assert_eq!(signal.to_string(), rendered);
            assert_eq!(
                parse(&format!("stopSignal: {input}\n")).stage.stop_signal,
                Some(signal)
            );
        }
    }
    for (alias, canonical) in [
        ("SIGIOT", StopSignal::Abrt),
        ("SIGCLD", StopSignal::Chld),
        ("SIGPOLL", StopSignal::Io),
        ("SIGUNUSED", StopSignal::Sys),
    ] {
        assert_eq!(alias.parse::<StopSignal>().unwrap(), canonical);
    }
}
#[test]
fn numeric_signals_and_absent_value() {
    for number in [0u8, 9, 255] {
        let signal = StopSignal::Number(number);
        assert_eq!(signal.to_string(), number.to_string());
        assert_eq!(
            parse(&format!("stopSignal: {number}\n")).stage.stop_signal,
            Some(signal)
        );
    }
    assert_eq!(
        parse("stopSignal: \"9\"\n").stage.stop_signal,
        Some(StopSignal::Number(9))
    );
    let dofigen = parse("fromImage: alpine\n");
    assert_eq!(dofigen.stage.stop_signal, None);
    let dockerfile = GenerationContext::from(dofigen)
        .generate_dockerfile()
        .unwrap();
    assert!(!dockerfile.contains("STOPSIGNAL"));
}
#[test]
fn yaml_and_json_inputs_are_supported() {
    let dofigen = parse("stopSignal: SIGTERM\n");
    assert_eq!(dofigen.stage.stop_signal, Some(StopSignal::Term));
    let effective = generate_effective_content(&dofigen).unwrap();
    assert_eq_sorted!(effective, "stopSignal: term\n");
    assert_eq!(parse(&effective).stage.stop_signal, Some(StopSignal::Term));
    let builders = parse("builders:\n  build:\n    stopSignal: 9\n");
    assert_eq!(
        builders.builders["build"].stop_signal,
        Some(StopSignal::Number(9))
    );
    assert_eq!(
        parse(r#"{"stopSignal": "SIGINT"}"#).stage.stop_signal,
        Some(StopSignal::Int)
    );
    assert_eq!(
        parse(r#"{"stopSignal": 15}"#).stage.stop_signal,
        Some(StopSignal::Number(15))
    );
}
#[cfg(any(feature = "json_schema", feature = "parse"))]
#[test]
fn json_serialization_is_canonical() {
    let dofigen = stage_with(StopSignal::Term);
    assert_eq_sorted!(
        serde_json::to_value(&dofigen).unwrap(),
        serde_json::json!({"stopSignal": "term"})
    );
    let dofigen = stage_with(StopSignal::Number(9));
    let json = serde_json::to_string(&dofigen).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap()["stopSignal"],
        serde_json::json!(9)
    );
    assert_eq!(parse(&json).stage.stop_signal, Some(StopSignal::Number(9)));
}
#[test]
fn invalid_stop_signals_are_rejected() {
    for input in [
        "stopSignal: SIGFOO\n",
        "stopSignal: term1\n",
        "stopSignal: 256\n",
        "stopSignal: -1\n",
        "stopSignal: 1.5\n",
        r#"{"stopSignal": 256}"#,
        "builders:\n  b:\n    stopSignal: SIGFOO\n",
    ] {
        assert!(
            DofigenContext::new().parse_from_string(input).is_err(),
            "Expected an error for {input:?}"
        );
    }
}
#[cfg(feature = "parse")]
mod dockerfile {
    use super::*;
    fn parse_dockerfile(content: &str) -> Result<Dofigen> {
        Dofigen::from_dockerfile(content.parse()?, None)
    }
    #[test]
    fn parses_signals_per_stage_and_generates_them_back() {
        let content = "FROM alpine AS build\nSTOPSIGNAL SIGINT\nSTOPSIGNAL term\nFROM build AS runtime\nSTOPSIGNAL 9\n";
        let dofigen = parse_dockerfile(content).unwrap();
        assert_eq!(
            dofigen.builders["build"].stop_signal,
            Some(StopSignal::Term)
        );
        assert_eq!(dofigen.stage.stop_signal, Some(StopSignal::Number(9)));
        let dockerfile = GenerationContext::from(dofigen)
            .generate_dockerfile()
            .unwrap();
        assert!(dockerfile.contains("# build\nFROM alpine AS build\nSTOPSIGNAL SIGTERM\n"));
        assert!(dockerfile.ends_with("STOPSIGNAL 9\n"));
    }
    #[test]
    fn dockerfile_round_trip() {
        for (signal, rendered) in [(StopSignal::Term, "SIGTERM"), (StopSignal::Number(9), "9")] {
            let dockerfile = GenerationContext::from(stage_with(signal))
                .generate_dockerfile()
                .unwrap();
            assert!(dockerfile.ends_with(&format!("STOPSIGNAL {rendered}\n")));
            let dofigen = parse_dockerfile(&dockerfile).unwrap();
            assert_eq!(dofigen.stage.stop_signal, Some(signal));
            let regenerated = GenerationContext::from(dofigen)
                .generate_dockerfile()
                .unwrap();
            assert_eq_sorted!(regenerated, dockerfile);
        }
    }
    #[test]
    fn invalid_stop_signal_is_an_error() {
        for content in ["SIGFOO", "256", "-1"] {
            let result = parse_dockerfile(&format!("FROM alpine\nSTOPSIGNAL {content}\n"));
            assert!(result.is_err(), "Expected an error for {content}");
        }
    }
}
