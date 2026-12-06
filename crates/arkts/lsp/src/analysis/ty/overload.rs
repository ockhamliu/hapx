//! Overload group model and deterministic, fail-closed candidate selection
//!
//! This module owns the **selection** half of overload resolution: given an
//! overload group's candidate signatures and a call site's argument types, it
//! answers which candidate the call denotes, or a **reason** it refused to
//! choose. It has no knowledge of HIR, scopes or files — the group gathering
//! (which declarations form a group, and each declaration's interned
//! parameter and return types) lives in [`crate::analysis::infer`] for a
//! same-scope `function` group and in the nominal environment
//! ([`crate::analysis::ty::NominalMember::overloads`]) for a class
//! method/constructor group, and the result is written into that
//! one shared inference result, so hover, completion, signature help and
//! diagnostics all read the same answer.
//!
//! # The deterministic ordering
//!
//! A candidate is **viable** when its declared parameter shape accepts the
//! argument count (a trailing rest parameter is unbounded, optional/defaulted
//! parameters may be omitted) *and* every supplied argument is assignable to
//! the corresponding parameter type. Viable candidates are ranked by
//!
//! 1. an exact arity match (`params.len() == arguments`, no rest) before a
//!    looser fit;
//! 2. fewer omitted optional parameters before more;
//! 3. a fixed parameter list before a rest list at the same fit;
//! 4. source order.
//!
//! A tie on 1-3 between the two best candidates is [`OverloadReason::Ambiguous`],
//! **not** a silent first-declaration pick: two candidates that the model
//! cannot tell apart must not produce a fabricated type. Source order is the
//! last resort only *after* the ranking has already made the choice unique,
//! which keeps the answer independent of the group's declaration order.
//!
//! # Fail closed
//!
//! Every path that cannot decide returns `Err(reason)` and the caller keeps
//! the recovery `unknown` type instead of a guessed overload:
//!
//! * an empty group is [`OverloadReason::Unknown`] (there was nothing to
//!   select from);
//! * no candidate accepts the arity or the argument types is
//!   [`OverloadReason::NoMatch`];
//! * a candidate whose parameter relation the model cannot decide (an unbound
//!   type parameter, a recovery sentinel, a rest parameter whose element type
//!   is unknown) is [`OverloadReason::UnsupportedShape`] — a `Verdict::Unknown`
//!   is never promoted to "assignable";
//! * exceeding the candidate/relation budget is
//!   [`OverloadReason::BudgetExhausted`], and abandons the whole request rather
//!   than returning a partial ranking.
//!
//! The reasons are data ([`OverloadReason::reason`]); the caller records them
//! in the shared inference result's ledger, which is what makes a give-up
//! observable instead of silent.

use super::{FnParam, TyData, TyId, TyInterner, Verdict, is_assignable};

/// Why an overload selection produced no candidate. Recorded by the caller's
/// ledger and surfaced through the POD façade.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OverloadReason {
    /// No candidate accepts the argument count or the argument types.
    NoMatch,
    /// Two or more candidates tied on the deterministic ordering.
    Ambiguous,
    /// A candidate's parameter relation is one this bounded model cannot
    /// decide (an unbound type parameter, a recovery sentinel, an unknown
    /// rest element).
    UnsupportedShape,
    /// The group was empty, so there was nothing to select from.
    Unknown,
    /// The candidate/relation budget was exhausted before the ranking finished.
    BudgetExhausted,
}

impl OverloadReason {
    /// The stable, machine-matchable word the ledger records.
    pub fn reason(self) -> &'static str {
        match self {
            OverloadReason::NoMatch => "no-match",
            OverloadReason::Ambiguous => "ambiguous",
            OverloadReason::UnsupportedShape => "unsupported-shape",
            OverloadReason::Unknown => "unknown",
            OverloadReason::BudgetExhausted => "budget-exhausted",
        }
    }
}

/// The explicit candidate/relation budget of one selection request. Every
/// candidate inspected and every argument relation checked spends one unit;
/// exhausting the budget abandons the request.
#[derive(Clone, Copy, Debug)]
pub struct OverloadBudget {
    remaining: usize,
}

impl OverloadBudget {
    /// The default per-request budget. Above every real ArkUI overload group
    /// (the largest rendered group is well under a dozen) while still bounding
    /// a pathological declaration list.
    pub const DEFAULT: usize = 32;

    pub fn new(limit: usize) -> OverloadBudget {
        OverloadBudget { remaining: limit }
    }

    fn spend(&mut self) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// One parameter's shape as selection reads it: the two properties that decide
/// whether an argument count fits, without the type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ParamShape {
    /// The parameter may be omitted (`?` or a default initializer).
    pub optional: bool,
    /// The parameter is a `...` rest parameter (unbounded).
    pub rest: bool,
}

/// A candidate's parameter shape in source order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CandidateShape {
    pub params: Vec<ParamShape>,
}

impl CandidateShape {
    /// The shape of a declared parameter list.
    pub fn of(params: &[FnParam]) -> CandidateShape {
        CandidateShape {
            params: params
                .iter()
                .map(|param| ParamShape {
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect(),
        }
    }

    /// The smallest number of arguments the candidate accepts: every parameter
    /// before the first omittable one.
    pub fn required(&self) -> usize {
        self.params
            .iter()
            .take_while(|param| !param.optional && !param.rest)
            .count()
    }

    /// Whether the candidate declares a rest parameter anywhere.
    pub fn has_rest(&self) -> bool {
        self.params.iter().any(|param| param.rest)
    }

    /// The largest number of arguments the candidate accepts (`usize::MAX`
    /// when a rest parameter absorbs the tail).
    pub fn maximum(&self) -> usize {
        if self.has_rest() {
            usize::MAX
        } else {
            self.params.len()
        }
    }

    /// Whether the candidate's shape accepts `arguments` arguments.
    pub fn accepts(&self, arguments: usize) -> bool {
        arguments >= self.required() && arguments <= self.maximum()
    }

    /// The ordering key at `arguments`: lower is better. The three components
    /// are whether the fit is *not* exact (a `true` first component sorts
    /// after every exact fit), the number of omitted optional parameters, and
    /// whether a rest parameter is involved. Source order is deliberately
    /// **not** part of the key — a tie here is what [`rank_shapes`] reports as
    /// ambiguous.
    pub fn key(&self, arguments: usize) -> (bool, usize, bool) {
        let exact = !self.has_rest() && self.params.len() == arguments;
        let omitted = self.params.len().saturating_sub(arguments);
        (!exact, omitted, self.has_rest())
    }
}

/// One fully instantiated candidate: its shape, its parameter types in source
/// order, and its return type.
#[derive(Clone, PartialEq, Debug)]
pub struct Candidate {
    pub shape: CandidateShape,
    /// The instantiated parameter types, parallel to `shape.params`.
    pub params: Vec<TyId>,
    pub ret: TyId,
}

impl Candidate {
    /// A candidate from an already-instantiated parameter list and return type.
    pub fn new(params: &[FnParam], ret: TyId) -> Candidate {
        Candidate {
            shape: CandidateShape::of(params),
            params: params.iter().map(|param| param.ty).collect(),
            ret,
        }
    }

    /// The parameter type the argument at `position` is related to: the
    /// declared parameter, or the element type of a rest parameter that
    /// absorbs the tail. `None` when a rest parameter's element type is not
    /// array-shaped and therefore cannot be read (the caller refuses rather
    /// than relating the argument to the array type).
    fn parameter_at(&self, types: &TyInterner, position: usize) -> Option<TyId> {
        if position < self.params.len() {
            let rest = self
                .shape
                .params
                .get(position)
                .is_some_and(|shape| shape.rest);
            if rest {
                return element_of(types, self.params[position]);
            }
            return Some(self.params[position]);
        }
        let last = self.params.len().checked_sub(1)?;
        let rest = self.shape.params.get(last).is_some_and(|shape| shape.rest);
        if rest {
            element_of(types, self.params[last])
        } else {
            None
        }
    }
}

/// The element type of an array-shaped type: `T[]`, `Array<T>` or
/// `ReadonlyArray<T>`.
fn element_of(types: &TyInterner, ty: TyId) -> Option<TyId> {
    types.with_data(ty, |data| match data {
        TyData::Array(element) => Some(*element),
        TyData::Reference(reference) => match reference.args.as_slice() {
            [element] if matches!(reference.path.as_ref(), "Array" | "ReadonlyArray") => {
                Some(*element)
            }
            _ => None,
        },
        _ => None,
    })
}

/// The arity/shape half of selection: which candidates accept `arguments`
/// arguments, and the unique best among them.
///
/// This is the **one** ordering rule. The shared inference query applies it to
/// a project-source group's candidates (with assignability on top), and the
/// SDK-surface presentation applies it to its declared signatures' shapes, so
/// a surface and a project declaration of the same shape select the same
/// candidate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Ranking {
    /// The candidates that accept the argument count, in source order.
    pub viable: Vec<usize>,
    /// The best candidate by [`CandidateShape::key`], ties broken by source
    /// order; `None` when no candidate accepts the count.
    pub best: Option<usize>,
    /// Whether the two best candidates tie on the key (before source order).
    pub ambiguous: bool,
}

/// Rank `shapes` for a call with `arguments` arguments.
pub fn rank_shapes(
    shapes: &[CandidateShape],
    arguments: usize,
    budget: &mut OverloadBudget,
) -> Result<Ranking, OverloadReason> {
    let mut viable = Vec::new();
    let mut best: Option<(usize, (bool, usize, bool))> = None;
    let mut ambiguous = false;
    for (index, shape) in shapes.iter().enumerate() {
        if !budget.spend() {
            return Err(OverloadReason::BudgetExhausted);
        }
        if !shape.accepts(arguments) {
            continue;
        }
        viable.push(index);
        let key = shape.key(arguments);
        match best {
            None => best = Some((index, key)),
            Some((_, best_key)) => match key.cmp(&best_key) {
                std::cmp::Ordering::Less => {
                    best = Some((index, key));
                    ambiguous = false;
                }
                std::cmp::Ordering::Equal => ambiguous = true,
                std::cmp::Ordering::Greater => {}
            },
        }
    }
    if best.is_some() && ambiguous {
        // The tie is real only when both members of it are still viable; the
        // surviving `best` proves one is, and `ambiguous` was set by another
        // equal key, which `accepts` already admitted.
        return Ok(Ranking {
            viable,
            best: None,
            ambiguous: true,
        });
    }
    Ok(Ranking {
        viable,
        best: best.map(|(index, _)| index),
        ambiguous: false,
    })
}

/// Select the candidate the call with argument types `args` denotes.
///
/// `candidates` are the group's signatures in source order, each already
/// instantiated with the call site's type arguments (explicit or inferred).
/// `Ok(index)` is the unique best candidate; `Err(reason)` is a fail-closed
/// refusal the caller records.
pub fn select(
    types: &TyInterner,
    candidates: &[Candidate],
    args: &[TyId],
    budget: &mut OverloadBudget,
) -> Result<usize, OverloadReason> {
    if candidates.is_empty() {
        return Err(OverloadReason::Unknown);
    }
    let mut proven: Vec<usize> = Vec::new();
    let mut saw_undecided = false;
    for (index, candidate) in candidates.iter().enumerate() {
        if !budget.spend() {
            return Err(OverloadReason::BudgetExhausted);
        }
        if !candidate.shape.accepts(args.len()) {
            continue;
        }
        let mut mismatched = false;
        let mut undecided = false;
        for (position, argument) in args.iter().enumerate() {
            if !budget.spend() {
                return Err(OverloadReason::BudgetExhausted);
            }
            let Some(target) = candidate.parameter_at(types, position) else {
                undecided = true;
                continue;
            };
            match is_assignable(types, *argument, target) {
                Verdict::Assignable => {}
                Verdict::NotAssignable => mismatched = true,
                Verdict::Unknown => undecided = true,
            }
        }
        if mismatched {
            continue;
        }
        if undecided {
            saw_undecided = true;
            continue;
        }
        proven.push(index);
    }
    if proven.is_empty() {
        // A candidate the model could not decide is not a candidate it can
        // reject: report the undecidable shape rather than "no overload
        // matches", which would claim a proof the model does not have.
        return Err(if saw_undecided {
            OverloadReason::UnsupportedShape
        } else {
            OverloadReason::NoMatch
        });
    }
    // Re-rank the proven subset through the one shared ordering so the
    // assignability filter and the shape rule can never drift apart.
    let shapes: Vec<CandidateShape> = proven
        .iter()
        .map(|index| candidates[*index].shape.clone())
        .collect();
    let ranking = rank_shapes(&shapes, args.len(), budget)?;
    if ranking.ambiguous {
        return Err(OverloadReason::Ambiguous);
    }
    ranking
        .best
        .map(|position| proven[position])
        .ok_or(OverloadReason::NoMatch)
}

/// The first argument position a candidate's own parameter relation rejects,
/// with the parameter type the argument was related to.
///
/// This is the **same** relation [`select`] applies, exposed for the one
/// consumer that must *explain* a refusal instead of choosing: the reference's
/// TS 2769 candidate line (`Overload 1 of 2, '(x: number): void', gave the
/// following error.` followed by the first failing argument) is derived from
/// it, so the explanation and the selection can never disagree.
///
/// `Ok(None)` means every supplied argument is assignable to its parameter.
/// `Err` means the relation is not decidable (an unreadable rest element, a
/// recovery sentinel, an unbound type parameter) or the budget is spent;
/// the caller suppresses the explanation rather than claiming a mismatch the
/// model did not prove.
pub fn first_mismatch(
    types: &TyInterner,
    candidate: &Candidate,
    args: &[TyId],
    budget: &mut OverloadBudget,
) -> Result<Option<(usize, TyId)>, OverloadReason> {
    for (position, argument) in args.iter().enumerate() {
        if !budget.spend() {
            return Err(OverloadReason::BudgetExhausted);
        }
        let Some(target) = candidate.parameter_at(types, position) else {
            return Err(OverloadReason::UnsupportedShape);
        };
        match is_assignable(types, *argument, target) {
            Verdict::Assignable => {}
            Verdict::NotAssignable => return Ok(Some((position, target))),
            Verdict::Unknown => return Err(OverloadReason::UnsupportedShape),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ty::TyInterner;

    fn shape(params: &[(bool, bool)]) -> CandidateShape {
        CandidateShape {
            params: params
                .iter()
                .map(|(optional, rest)| ParamShape {
                    optional: *optional,
                    rest: *rest,
                })
                .collect(),
        }
    }

    fn shapes(list: &[&[(bool, bool)]]) -> Vec<CandidateShape> {
        list.iter().map(|params| shape(params)).collect()
    }

    #[test]
    fn exact_arity_wins_over_an_optional_fit() {
        let list = shapes(&[&[(false, false), (true, false)], &[(false, false)]]);
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let ranking = rank_shapes(&list, 1, &mut budget).expect("ranked");
        assert_eq!(ranking.best, Some(1), "the exact one-parameter signature");
        assert!(!ranking.ambiguous);
        assert_eq!(ranking.viable, vec![0, 1]);
    }

    #[test]
    fn fewer_omitted_optional_parameters_wins() {
        let list = shapes(&[
            &[(false, false), (true, false), (true, false)],
            &[(false, false), (true, false)],
        ]);
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let ranking = rank_shapes(&list, 1, &mut budget).expect("ranked");
        assert_eq!(ranking.best, Some(1));
    }

    #[test]
    fn two_identical_shapes_are_ambiguous() {
        let list = shapes(&[&[(false, false)], &[(false, false)]]);
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let ranking = rank_shapes(&list, 1, &mut budget).expect("ranked");
        assert!(ranking.ambiguous);
        assert_eq!(ranking.best, None);
    }

    #[test]
    fn a_rest_candidate_accepts_the_tail() {
        let list = shapes(&[&[(false, false)], &[(false, false), (false, true)]]);
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let ranking = rank_shapes(&list, 3, &mut budget).expect("ranked");
        assert_eq!(ranking.best, Some(1));
        assert_eq!(ranking.viable, vec![1]);
    }

    #[test]
    fn no_candidate_accepting_the_arity_is_a_no_match() {
        let list = shapes(&[&[(false, false)]]);
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let ranking = rank_shapes(&list, 2, &mut budget).expect("ranked");
        assert_eq!(ranking.best, None);
        assert!(ranking.viable.is_empty());
    }

    #[test]
    fn an_exhausted_budget_refuses_rather_than_truncating() {
        let list = shapes(&[&[(false, false)], &[(false, false)]]);
        let mut budget = OverloadBudget::new(1);
        assert_eq!(
            rank_shapes(&list, 1, &mut budget),
            Err(OverloadReason::BudgetExhausted)
        );
    }

    #[test]
    fn select_relates_arguments_by_assignability() {
        let types = TyInterner::new();
        let number = types.number();
        let string = types.string();
        let candidates = vec![
            Candidate {
                shape: shape(&[(false, false)]),
                params: vec![number],
                ret: string,
            },
            Candidate {
                shape: shape(&[(false, false)]),
                params: vec![string],
                ret: number,
            },
        ];
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &candidates, &[string], &mut budget),
            Ok(1),
            "the string overload"
        );
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(select(&types, &candidates, &[number], &mut budget), Ok(0));
    }

    #[test]
    fn select_refuses_when_no_candidate_is_assignable() {
        let types = TyInterner::new();
        let number = types.number();
        let boolean = types.boolean();
        let candidates = vec![Candidate {
            shape: shape(&[(false, false)]),
            params: vec![number],
            ret: number,
        }];
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &candidates, &[boolean], &mut budget),
            Err(OverloadReason::NoMatch)
        );
    }

    #[test]
    fn select_refuses_an_empty_group_as_unknown() {
        let types = TyInterner::new();
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &[], &[], &mut budget),
            Err(OverloadReason::Unknown)
        );
    }

    #[test]
    fn select_is_ambiguous_when_two_candidates_tie() {
        let types = TyInterner::new();
        let number = types.number();
        let string = types.string();
        let candidates = vec![
            Candidate {
                shape: shape(&[(false, false), (true, false)]),
                params: vec![number, string],
                ret: number,
            },
            Candidate {
                shape: shape(&[(false, false), (true, false)]),
                params: vec![number, string],
                ret: string,
            },
        ];
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &candidates, &[number, string], &mut budget),
            Err(OverloadReason::Ambiguous)
        );
    }

    #[test]
    fn select_reads_a_rest_parameter_through_its_element_type() {
        let types = TyInterner::new();
        let number = types.number();
        let string = types.string();
        let strings = types.array(string);
        let candidates = vec![Candidate {
            shape: shape(&[(false, false), (false, true)]),
            params: vec![number, strings],
            ret: number,
        }];
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &candidates, &[number, string, string], &mut budget),
            Ok(0)
        );
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        assert_eq!(
            select(&types, &candidates, &[number, number], &mut budget),
            Err(OverloadReason::NoMatch)
        );
    }
}
