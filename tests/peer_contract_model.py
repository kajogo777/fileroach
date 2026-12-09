"""Independent acceptance model for the symmetric peer behavior contract.

Works on fully observed single paths. Transport, filesystem identity, and the
durability of installation evidence are separate integration-test boundaries.
"""

from dataclasses import dataclass, replace
from enum import Enum, auto
from itertools import product
import unittest


class Entry(Enum):
    ABSENT = auto()
    ORIGINAL = auto()
    A_EDIT = auto()
    B_EDIT = auto()
    OUTSIDE_SCOPE = auto()
    UNOBSERVED = auto()


class Direction(Enum):
    BOTH = auto()
    SEND = auto()
    RECEIVE = auto()


class Outcome(Enum):
    CONVERGED = auto()
    SEND = auto()
    RECEIVE = auto()
    CONFLICT = auto()
    OUTSIDE_SCOPE = auto()
    BLOCKED = auto()
    WAIT = auto()
    UNCERTAIN = auto()


@dataclass(frozen=True)
class Operation:
    identity: str
    pair: str
    scope: int
    direction: Outcome
    before: Entry
    after: Entry


@dataclass(frozen=True)
class Receipt:
    applied: Operation
    generation: int


@dataclass(frozen=True)
class View:
    local: Entry
    remote: Entry
    common: Entry | None = None
    newly_shared: bool = False
    local_policy: Direction = Direction.BOTH
    remote_policy: Direction = Direction.BOTH

    def admit(self, direction):
        if direction is Outcome.SEND:
            permitted = (self.local_policy is not Direction.RECEIVE
                         and self.remote_policy is not Direction.SEND)
        else:
            permitted = (self.remote_policy is not Direction.RECEIVE
                         and self.local_policy is not Direction.SEND)
        return direction if permitted else Outcome.BLOCKED


def decide(view, pending=None, receipt=None, receiver_generation=None):
    sides = view.local, view.remote
    if Entry.OUTSIDE_SCOPE in sides:
        return Outcome.OUTSIDE_SCOPE
    if Entry.UNOBSERVED in sides:
        return Outcome.WAIT
    if view.local is view.remote:
        return Outcome.CONVERGED

    common = view.common
    if pending:
        if (receipt and receipt.applied == pending and receiver_generation is not None
                and 0 < receipt.generation <= receiver_generation):
            common = pending.after
        else:
            source, destination = sides if pending.direction is Outcome.SEND else sides[::-1]
            if source is pending.after and destination is pending.before:
                return view.admit(pending.direction)
            return Outcome.UNCERTAIN

    if common is None:
        if not view.newly_shared:
            return Outcome.UNCERTAIN
        common = Entry.ABSENT

    if view.local is common:
        return view.admit(Outcome.RECEIVE)
    if view.remote is common:
        return view.admit(Outcome.SEND)
    return Outcome.CONFLICT


class PeerContract(unittest.TestCase):
    def test_each_direction_requires_both_permissions(self):
        for local, remote in product(Direction, repeat=2):
            view = View(Entry.A_EDIT, Entry.ORIGINAL, Entry.ORIGINAL,
                        local_policy=local, remote_policy=remote)
            permitted = (local in (Direction.SEND, Direction.BOTH)
                         and remote in (Direction.RECEIVE, Direction.BOTH))
            self.assertEqual(decide(view), Outcome.SEND if permitted else Outcome.BLOCKED)

    def test_exhaustive_single_path_view_is_symmetric(self):
        checkpoints = (None, Entry.ABSENT, Entry.ORIGINAL, Entry.A_EDIT, Entry.B_EDIT)
        reversed_outcome = {Outcome.SEND: Outcome.RECEIVE, Outcome.RECEIVE: Outcome.SEND}
        for a, b, checkpoint, new, a_policy, b_policy in product(
                Entry, Entry, checkpoints, (False, True), Direction, Direction):
            forward = View(a, b, checkpoint, new, a_policy, b_policy)
            reverse = View(b, a, checkpoint, new, b_policy, a_policy)
            result = decide(forward)
            self.assertEqual(decide(reverse), reversed_outcome.get(result, result), forward)
            if Entry.OUTSIDE_SCOPE in (a, b):
                self.assertEqual(result, Outcome.OUTSIDE_SCOPE)
            elif Entry.UNOBSERVED in (a, b):
                self.assertEqual(result, Outcome.WAIT)
            elif a is not b and checkpoint is None and not new:
                self.assertEqual(result, Outcome.UNCERTAIN)

    def test_known_delete_and_fresh_seed_give_different_outcomes(self):
        existing = View(Entry.ABSENT, Entry.ORIGINAL, Entry.ORIGINAL)
        replacement = replace(existing, common=None, newly_shared=True)
        self.assertEqual(decide(existing), Outcome.SEND)
        self.assertEqual(decide(replacement), Outcome.RECEIVE)
        self.assertEqual(decide(replace(existing, common=None)), Outcome.UNCERTAIN)

    def test_lost_ack_then_delete_can_resume_from_either_side(self):
        pending = Operation("edit", "pair", 1, Outcome.SEND, Entry.ORIGINAL, Entry.A_EDIT)
        view = View(Entry.ABSENT, Entry.A_EDIT, Entry.ORIGINAL)
        self.assertEqual(decide(view, pending, Receipt(pending, 4), 4), Outcome.SEND)

        reverse = View(view.remote, view.local, view.common)
        reverse_pending = replace(pending, direction=Outcome.RECEIVE)
        self.assertEqual(decide(reverse, reverse_pending, Receipt(reverse_pending, 4), 4),
                         Outcome.RECEIVE)
        self.assertEqual(decide(replace(view, remote=Entry.B_EDIT), pending, Receipt(pending, 4), 5),
                         Outcome.CONFLICT)
        self.assertEqual(decide(replace(view, remote_policy=Direction.SEND), pending,
                                Receipt(pending, 4), 4), Outcome.BLOCKED)

    def test_unrelated_or_rolled_back_receipt_cannot_license_a_delete(self):
        pending = Operation("edit", "pair", 1, Outcome.SEND, Entry.ORIGINAL, Entry.A_EDIT)
        view = View(Entry.ABSENT, Entry.A_EDIT, Entry.ORIGINAL)
        cases = (
            (None, 4),
            (Receipt(replace(pending, identity="other"), 4), 4),
            (Receipt(replace(pending, pair="other"), 4), 4),
            (Receipt(replace(pending, scope=0), 4), 4),
            (Receipt(replace(pending, after=Entry.B_EDIT), 4), 4),
            (Receipt(pending, 4), 3),
        )
        for receipt, generation in cases:
            self.assertEqual(decide(view, pending, receipt, generation), Outcome.UNCERTAIN)

    def test_pending_operation_can_retry_only_at_its_preconditions(self):
        pending = Operation("edit", "pair", 1, Outcome.SEND, Entry.ORIGINAL, Entry.A_EDIT)
        view = View(Entry.A_EDIT, Entry.ORIGINAL, Entry.ORIGINAL)
        self.assertEqual(decide(view, pending), Outcome.SEND)
        self.assertEqual(decide(replace(view, remote=Entry.B_EDIT), pending), Outcome.UNCERTAIN)
        self.assertEqual(decide(replace(view, local=Entry.ABSENT), pending), Outcome.UNCERTAIN)


if __name__ == "__main__":
    unittest.main()
