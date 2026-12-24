//! The loop of `interactive_models` around the questions and answers of `interactive`:
//! ask, turn the answers into decisions, plan again, and repeat until nothing is left to ask.

use crate::interactive::{Answer, Flow, Prompt, Question, apply_answer, questions, still_open};
use crate::memory::Declined;
use crate::planning::Decisions;
use crate::runner::Staged;

/// How many answers to one question we can't use before `interactive_models` stops.
const MAX_TRIES: usize = 5;

/// The questions of every datasource, with the datasource's index. If there are rename
/// questions, only those. `Err` when any datasource has a conflict that no answer fixes,
/// and then nothing is asked anywhere.
pub(super) fn collect_questions(
    staged: &[Staged],
    decisions: &[Decisions],
    declined: &[Vec<Declined>],
) -> Result<Vec<(usize, Question)>, ()> {
    let mut out = Vec::new();
    let mut unfixable = false;
    for (i, s) in staged.iter().enumerate() {
        let mut asked_before = s.doc.declined_tighten.clone();
        asked_before.extend(declined[i].iter().cloned());
        match questions(s.datasource(), s.conflicts(), s.infos(), &asked_before) {
            Ok(qs) => out.extend(
                (qs.into_iter())
                    .filter(|q| !already_tightened(q, &decisions[i]))
                    .map(|q| (i, q)),
            ),
            Err(_) => unfixable = true,
        }
    }
    if unfixable {
        return Err(());
    }
    // A rename answer changes the rest of the plan. The old name isn't dropped and the new
    // one isn't added, so a NOT NULL conflict on it may go away. We ask the renames first,
    // and the other questions on the plan made with those answers
    if out.iter().any(|(_, q)| is_rename(q)) {
        out.retain(|(_, q)| is_rename(q));
    }
    Ok(out)
}

fn is_rename(question: &Question) -> bool {
    matches!(
        question,
        Question::TableRename { .. } | Question::ColumnRename { .. }
    )
}

fn already_tightened(question: &Question, d: &Decisions) -> bool {
    matches!(question, Question::Tighten { table, column, .. }
        if d.tighten.contains(&(table.clone(), column.clone())))
}

pub(super) enum Asked {
    /// An answer, now or earlier, changed the decisions.
    Progress,
    Nothing,
    /// The user didn't confirm an op, gave no usable answer, or the prompt failed.
    Stop,
    /// The user aborted (`a`, or the input is closed).
    Abort,
}

pub(super) async fn ask_all(
    asked: Vec<(usize, Question)>,
    prompt: &mut Option<Box<dyn Prompt + Send>>,
    decisions: &mut [Decisions],
    declined: &mut [Vec<Declined>],
) -> Asked {
    let mut progress = false;
    for (i, question) in asked {
        let (d, declined) = (&mut decisions[i], &mut declined[i]);
        // An earlier answer may have settled it, or used one of its options
        let Some(question) = still_open(&question, d) else {
            progress = true;
            continue;
        };
        let mut reason = None;
        let mut tries = 0;
        loop {
            if tries == MAX_TRIES {
                return Asked::Stop;
            }
            tries += 1;
            // A failed prompt isn't an abort by the user, so the conflicts stay
            let Some(answer) = ask(prompt, reason.take(), &question).await else {
                return Asked::Stop;
            };
            match apply_answer(&question, &answer, d, declined) {
                Ok(Flow::Abort) => return Asked::Abort,
                // The conflict stays, nothing else can make the plan go through
                Ok(Flow::Continue)
                    if matches!((&question, &answer), (Question::Confirm { .. }, Answer::No)) =>
                {
                    return Asked::Stop;
                }
                Ok(Flow::Continue) => {
                    progress = true;
                    break;
                }
                Err(why) => reason = Some(why),
            }
        }
    }
    if progress {
        Asked::Progress
    } else {
        Asked::Nothing
    }
}

/// Asks on a blocking thread. The prompt moves there and comes back with the answer.
/// `None` when the prompt failed. A prompt that panicked is gone, so nothing more is asked.
async fn ask(
    prompt: &mut Option<Box<dyn Prompt + Send>>,
    reason: Option<String>,
    question: &Question,
) -> Option<Answer> {
    let mut p = prompt.take()?;
    let question = question.clone();
    let asked = tokio::task::spawn_blocking(move || {
        if let Some(reason) = reason {
            p.tell(&reason);
        }
        let answer = p.ask(&question);
        (p, answer)
    })
    .await;
    match asked {
        Ok((p, answer)) => {
            *prompt = Some(p);
            Some(answer)
        }
        Err(error) => {
            tracing::error!(%error, "the migration prompt failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnDef, Logical};
    use crate::op::ConfirmKey;
    use crate::test_support::{id, q};
    use canyon_core::types::SqlType;
    use std::sync::{Arc, Mutex};

    /// Gives the answers in order, then aborts. It keeps what it was asked and told.
    struct Scripted {
        answers: std::vec::IntoIter<Answer>,
        log: Log,
    }

    impl Prompt for Scripted {
        fn ask(&mut self, question: &Question) -> Answer {
            if let Ok(mut log) = self.log.lock() {
                log.push(format!(
                    "ask {}",
                    crate::interactive::render(question)
                        .lines()
                        .next()
                        .unwrap_or("")
                ));
            }
            self.answers.next().unwrap_or(Answer::Abort)
        }

        fn tell(&mut self, reason: &str) {
            if let Ok(mut log) = self.log.lock() {
                log.push(format!("tell {reason}"));
            }
        }
    }

    type Log = Arc<Mutex<Vec<String>>>;

    fn scripted(answers: Vec<Answer>) -> (Option<Box<dyn Prompt + Send>>, Log) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let prompt = Scripted {
            answers: answers.into_iter(),
            log: Arc::clone(&log),
        };
        (Some(Box::new(prompt)), log)
    }

    fn confirm() -> Question {
        Question::Confirm {
            datasource: "a".into(),
            key: ConfirmKey::rebuild(&q("player")),
            what: "rebuild table player".into(),
        }
    }

    fn rename() -> Question {
        Question::TableRename {
            datasource: "a".into(),
            old: q("player"),
            candidates: vec![q("athlete")],
        }
    }

    fn tighten() -> Question {
        Question::Tighten {
            datasource: "a".into(),
            table: q("player"),
            column: id("age"),
            from: Logical::Known(SqlType::BigInt),
            to: SqlType::Int,
        }
    }

    async fn run(
        asked: Vec<Question>,
        answers: Vec<Answer>,
    ) -> (Asked, Decisions, Vec<Declined>, Vec<String>) {
        let (mut prompt, log) = scripted(answers);
        let mut decisions = vec![Decisions::default()];
        let mut declined = vec![Vec::new()];
        let asked = asked.into_iter().map(|q| (0, q)).collect();
        let outcome = ask_all(asked, &mut prompt, &mut decisions, &mut declined).await;
        let log = log.lock().map(|l| l.clone()).unwrap_or_default();
        let (Some(d), Some(declined)) = (decisions.pop(), declined.pop()) else {
            unreachable!("one datasource")
        };
        (outcome, d, declined, log)
    }

    // A current-thread runtime, because asking must not need `block_in_place`
    #[tokio::test(flavor = "current_thread")]
    async fn a_yes_is_recorded() {
        let (outcome, d, _, log) = run(vec![confirm()], vec![Answer::Yes]).await;
        assert!(matches!(outcome, Asked::Progress));
        assert!(d.confirmed.contains(&ConfirmKey::rebuild(&q("player"))));
        assert_eq!(log.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_no_to_a_confirmation_stops() {
        let (outcome, d, _, log) = run(vec![confirm(), tighten()], vec![Answer::No]).await;
        assert!(matches!(outcome, Asked::Stop));
        assert!(d.confirmed.is_empty());
        assert_eq!(log.len(), 1, "nothing asked after the no: {log:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bad_answer_is_asked_again_with_the_reason() {
        let answers = vec![Answer::Choose(5), Answer::Choose(0)];
        let (outcome, d, _, log) = run(vec![rename()], answers).await;
        assert!(matches!(outcome, Asked::Progress));
        assert_eq!(d.table_renames.get(&q("player")), Some(&Some(q("athlete"))));
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(log[1].starts_with("tell "), "{log:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn endless_bad_answers_stop() {
        let answers = vec![Answer::Yes; MAX_TRIES + 3];
        let (outcome, _, _, log) = run(vec![rename()], answers).await;
        assert!(matches!(outcome, Asked::Stop));
        assert_eq!(
            log.iter().filter(|l| l.starts_with("ask")).count(),
            MAX_TRIES
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_closed_prompt_aborts() {
        let (outcome, ..) = run(vec![tighten(), rename()], vec![Answer::No]).await;
        assert!(matches!(outcome, Asked::Abort));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_panicking_prompt_stops_without_aborting() {
        struct Panics;
        impl Prompt for Panics {
            fn ask(&mut self, _: &Question) -> Answer {
                panic!("the prompt broke")
            }
        }
        let mut prompt: Option<Box<dyn Prompt + Send>> = Some(Box::new(Panics));
        let mut decisions = vec![Decisions::default()];
        let mut declined = vec![Vec::new()];
        let outcome = ask_all(
            vec![(0, rename())],
            &mut prompt,
            &mut decisions,
            &mut declined,
        )
        .await;
        assert!(matches!(outcome, Asked::Stop), "the conflicts stay");
        assert!(prompt.is_none(), "the panicked prompt is gone");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_declined_tighten_is_kept_for_the_snapshot() {
        let (outcome, d, declined, _) = run(vec![tighten()], vec![Answer::No]).await;
        assert!(matches!(outcome, Asked::Progress));
        assert!(d.tighten.is_empty());
        assert_eq!(
            declined,
            [Declined {
                table: q("player"),
                column: id("age"),
                column_type: SqlType::Int,
            }]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_name_taken_by_an_earlier_answer_is_not_offered_again() {
        let column = |name: &str| ColumnDef {
            name: id(name),
            ty: Logical::Known(SqlType::Int),
            nullable: true,
            default: None,
            extra: Default::default(),
        };
        let rename = |removed: &str| Question::ColumnRename {
            datasource: "a".into(),
            table: q("player"),
            removed: column(removed),
            added: vec![column("c")],
        };
        // `a` takes `c`, so `b` has nothing left and is settled without asking
        let (outcome, d, _, log) =
            run(vec![rename("a"), rename("b")], vec![Answer::Choose(0)]).await;
        assert!(matches!(outcome, Asked::Progress));
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(d.column_renames.get(&(q("player"), id("b"))), Some(&None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nothing_to_ask_is_no_progress() {
        let (outcome, ..) = run(Vec::new(), Vec::new()).await;
        assert!(matches!(outcome, Asked::Nothing));
    }

    #[test]
    fn tighten_offers_already_accepted_are_skipped() {
        let mut d = Decisions::default();
        assert!(!already_tightened(&tighten(), &d));
        d.tighten.insert((q("player"), id("age")));
        assert!(already_tightened(&tighten(), &d));
        assert!(!already_tightened(&rename(), &d));
    }
}
