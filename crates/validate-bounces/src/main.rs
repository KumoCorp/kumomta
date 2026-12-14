use anyhow::anyhow;
use bounce_classify::{
    BounceClass, BounceClassifier, BounceClassifierBuilder, BounceClassifierFile,
};
use clap::Parser;
use ordermap::OrderMap;
use rfc5321::Response;
use serde::Deserialize;
use std::fmt::Write;

/// KumoMTA bounce classification configuration validator
///
/// Full docs available at: <https://docs.kumomta.com>
#[derive(Debug, Parser)]
#[command(about)]
struct Opt {
    /// Classifier rule files, in the order that they are loaded by the bounce
    /// classifier. The first matching rule wins.
    files: Vec<String>,

    /// A TOML file of sample SMTP responses, in the same `[rules]` format
    /// as a classifier rule file but listing responses instead of regex
    /// patterns. Each response must be classified as the class it is
    /// listed under. May be repeated.
    ///
    /// Rules that do not determine the class of any sample are reported
    /// as an error, because they are either untested or unreachable.
    #[arg(long)]
    samples: Vec<String>,
}

#[derive(Deserialize, Debug)]
struct SampleFile {
    rules: OrderMap<BounceClass, Vec<String>>,
}

#[derive(Debug)]
struct Rule {
    file: String,
    class: BounceClass,
    pattern: String,
}

#[derive(Debug)]
struct Sample {
    /// The bounce class that `response` is expected to be classified as
    class: BounceClass,
    /// The SMTP response text as it appears on the wire
    response: String,
}

struct RuleSet {
    /// Every rule, in the order that it was added to `classifier`
    rules: Vec<Rule>,
    classifier: BounceClassifier,
}

impl RuleSet {
    fn load(files: &[String]) -> anyhow::Result<Self> {
        let mut decoded = vec![];
        for file_name in files {
            let file = BounceClassifierFile::load(file_name).map_err(|err| anyhow!("{err}"))?;
            decoded.push((file_name.clone(), file));
        }
        Self::new(decoded)
    }

    fn new(files: Vec<(String, BounceClassifierFile)>) -> anyhow::Result<Self> {
        let mut rules = vec![];
        let mut builder = BounceClassifierBuilder::new();
        for (file_name, file) in files {
            for (class, patterns) in &file.rules {
                for pattern in patterns {
                    rules.push(Rule {
                        file: file_name.clone(),
                        class: class.clone(),
                        pattern: pattern.clone(),
                    });
                }
            }
            builder.merge(file);
        }
        let classifier = builder.build().map_err(|err| anyhow!("{err}"))?;
        Ok(Self { rules, classifier })
    }
}

fn load_samples(samples_files: &[String]) -> anyhow::Result<Vec<Sample>> {
    let mut samples = vec![];
    for samples_file in samples_files {
        let data = std::fs::read_to_string(samples_file)
            .map_err(|err| anyhow!("reading file: {samples_file}: {err:#}"))?;
        let decoded: SampleFile = toml::from_str(&data)
            .map_err(|err| anyhow!("decoding {samples_file} as SampleFile: {err:#}"))?;

        for (class, responses) in decoded.rules {
            for response in responses {
                samples.push(Sample {
                    class: class.clone(),
                    response,
                });
            }
        }
    }
    Ok(samples)
}

struct SampleReport<'a> {
    failures: Vec<String>,
    /// Rules whose pattern is never the first to match a sample.
    unexercised: Vec<&'a Rule>,
}

/// Classifies each sample with `rule_set`, and reports the samples that
/// fail to parse or receive an unexpected class, along with the rules
/// whose pattern is never the first to match a sample.
fn check_samples<'a>(rule_set: &'a RuleSet, samples: &[Sample]) -> SampleReport<'a> {
    let mut failures = vec![];
    let mut exercised = vec![false; rule_set.rules.len()];

    for sample in samples {
        let response = match Response::parse(&sample.response) {
            Ok(response) => response,
            Err(err) => {
                failures.push(format!(
                    "{:?}: not a valid SMTP response: {err}",
                    sample.response
                ));
                continue;
            }
        };

        if let Some(idx) = rule_set
            .classifier
            .matching_rule(&response.to_single_line())
        {
            if let Some(flag) = exercised.get_mut(idx) {
                *flag = true;
            }
        }

        let got = rule_set.classifier.classify_response(&response);
        if got != sample.class {
            failures.push(format!(
                "{:?}: expected {} but got {}",
                sample.response,
                String::from(sample.class.clone()),
                String::from(got)
            ));
        }
    }

    let unexercised = rule_set
        .rules
        .iter()
        .zip(exercised)
        .filter_map(|(rule, exercised)| (!exercised).then_some(rule))
        .collect();

    SampleReport {
        failures,
        unexercised,
    }
}

/// Formats `rules` grouped by file and then by class.
fn format_rules(rules: &[&Rule]) -> String {
    let mut by_file: OrderMap<&str, OrderMap<String, Vec<&str>>> = OrderMap::new();
    for rule in rules {
        by_file
            .entry(&rule.file)
            .or_default()
            .entry(String::from(rule.class.clone()))
            .or_default()
            .push(&rule.pattern);
    }

    let mut out = String::new();
    for (file, by_class) in &by_file {
        writeln!(out, "{file}:").ok();
        for (class, patterns) in by_class {
            writeln!(out, "  {class}:").ok();
            for pattern in patterns {
                writeln!(out, "    - {pattern:?}").ok();
            }
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn main() -> anyhow::Result<()> {
    let opts = Opt::parse();

    let rule_set = RuleSet::load(&opts.files)?;

    if !opts.samples.is_empty() {
        let samples = load_samples(&opts.samples)?;
        let report = check_samples(&rule_set, &samples);

        let mut errors = vec![];
        if !report.failures.is_empty() {
            errors.push(format!(
                "{} sample(s) failed:\n{}",
                report.failures.len(),
                report.failures.join("\n")
            ));
        }
        if !report.unexercised.is_empty() {
            errors.push(format!(
                "{} rule(s) do not decide the class of any sample; \
                 either add a sample that they match, or move them ahead of \
                 the earlier rule that matches first:\n{}",
                report.unexercised.len(),
                format_rules(&report.unexercised)
            ));
        }
        if !errors.is_empty() {
            anyhow::bail!("{}", errors.join("\n\n"));
        }
    }

    println!("OK");

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    fn rule_set(toml_text: &str) -> RuleSet {
        let file: BounceClassifierFile = toml::from_str(toml_text).unwrap();
        RuleSet::new(vec![("test.toml".to_string(), file)]).unwrap()
    }

    fn sample(class: &str, response: &str) -> Sample {
        Sample {
            class: BounceClass::from(class.to_string()),
            response: response.to_string(),
        }
    }

    #[test]
    fn shadowed_rule_is_unexercised() {
        let rule_set = rule_set(
            r#"
[rules]
ProtocolErrors = ["^\\d{3} [45]\\.5\\.\\d+ "]
TooManyRecipients = ["^[45]\\d{2} [45]\\.5\\.3 "]
            "#,
        );
        let samples = [sample("ProtocolErrors", "550 5.5.3 too many recipients")];

        let report = check_samples(&rule_set, &samples);
        k9::assert_equal!(report.failures, Vec::<String>::new());
        k9::assert_equal!(
            format_rules(&report.unexercised),
            "test.toml:\n  TooManyRecipients:\n    - \"^[45]\\\\d{2} [45]\\\\.5\\\\.3 \""
        );
    }

    #[test]
    fn misclassified_and_malformed_samples_fail() {
        let rule_set = rule_set(
            r#"
[rules]
InvalidRecipient = ["^550 5\\.1\\.1 "]
            "#,
        );
        let samples = [
            sample("InvalidRecipient", "550 5.1.1 no such user"),
            sample("SpamBlock", "550 5.1.1 no such user"),
            sample("InvalidRecipient", "bogus"),
        ];

        let report = check_samples(&rule_set, &samples);
        k9::assert_equal!(
            report.failures,
            vec![
                "\"550 5.1.1 no such user\": expected SpamBlock but got InvalidRecipient"
                    .to_string(),
                "\"bogus\": not a valid SMTP response: malformed response line: \"bogus\""
                    .to_string(),
            ]
        );
        k9::assert_equal!(report.unexercised.len(), 0);
    }
}
