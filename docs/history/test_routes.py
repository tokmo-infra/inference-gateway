"""Executable design contract, not a deployable proxy. All credentials/IDs are synthetic."""
from dataclasses import dataclass, replace
import re
import unittest


OLD, NEW = "old", "new"
# An issuer epoch is distinct from a physical host. The new epoch can never issue old IDs.
ID = re.compile(r"resp_shim_([a-z0-9]{1,16})_[0-9a-f]{32}_[0-9a-f]{32}\Z")
OLD_ID = "resp_shim_test61_" + "a" * 32 + "_" + "1" * 32
NEW_ID = "resp_shim_epoch2_" + "b" * 32 + "_" + "2" * 32
UNKNOWN = "resp_shim_unknown_" + "c" * 32 + "_" + "3" * 32
# Distinct objects stand for separately validated, audience-bound credentials/contexts.
# There is deliberately no operation that turns a channel credential into an old one.
OLD_ALICE, OLD_BOB, NEW_ALICE, NEW_BOB = (object() for _ in range(4))


@dataclass(frozen=True)
class Policy:
    activated: bool = False
    authenticated_l7: bool = False
    writer_fenced: bool = False
    original_auth_path: bool = False
    classifier: str = ""   # reviewed issuer epochs OR authoritative positive registry
    pause_first_turns: bool = False


SPLIT = Policy(True, True, True, True, "issuer")


class Harness:
    def __init__(self):
        self.tried = []
        self.registry = {OLD_ID: {OLD}, NEW_ID: {NEW}}
        self.ids = {OLD: {OLD_ID: OLD_ALICE}, NEW: {NEW_ID: NEW_ALICE}}
        self.forced_status = None
        self.ever_split = False
        self.writers = {OLD: {"legacy-shard"}, NEW: {"active-candidate"}}
        self.serial = 0
        self.published = []

    def owner(self, which, parent, credential, store):
        self.tried.append((which, parent, credential, store))
        if credential not in ((OLD_ALICE, OLD_BOB) if which == OLD else (NEW_ALICE, NEW_BOB)):
            return 401
        if self.forced_status:
            return self.forced_status
        if parent is not None and self.ids[which].get(parent) is not credential:
            return 404  # exact ID + scope check at owner, not at selector
        return 200

    def submit(self, policy, body, *, legacy=None, channel=None, authenticated=True):
        parent = body.get("previous_response_id")
        store = body.get("store", True)
        if not policy.activated:
            # Existing path stays intact for the whole API, including first turns.
            if self.ever_split:
                return 503
            return self.owner(OLD, parent, legacy, store)
        if not (policy.authenticated_l7 and policy.original_auth_path and policy.writer_fenced):
            return 503  # after new IDs exist, never silently revert the whole path
        if not authenticated:
            return 401
        if any(k in body for k in ("conversation", "previous_input_messages", "prompt", "background")):
            return 400  # this narrow design has no routing proof for these forms
        if policy.classifier not in ("issuer", "registry"):
            return 503
        if policy.classifier == "registry" and self.registry is None:
            return 503  # also cannot register a newly issued root
        self.ever_split = True
        if parent is None:
            if policy.pause_first_turns:
                return 503
            which = NEW
        elif not isinstance(parent, str) or not (parsed := ID.fullmatch(parent)):
            return 404
        elif policy.classifier == "issuer":
            which = {"test61": OLD, "test62": OLD, "epoch2": NEW}.get(parsed[1])
        else:
            owners = self.registry.get(parent, set())
            which = next(iter(owners)) if len(owners) == 1 else None
        if which not in (OLD, NEW):
            return 404
        if len(self.writers[which]) != 1:
            return 503
        cred = legacy if which == OLD else channel
        if cred is None:
            return 401
        issued = None
        if policy.classifier == "registry" and store:
            # Stub for the issuer's atomic reservation, before a writer or SSE can expose an ID.
            self.serial += 1
            root = parent.rsplit("_", 1)[0] if parent else f"resp_shim_epoch2_{self.serial:032x}"
            issued = f"{root}_{self.serial:032x}"
            if issued in self.registry:
                return 503
            self.registry[issued] = {which}
        status = self.owner(which, parent, cred, store)
        if status == 200 and issued is not None:
            self.ids[which][issued] = cred
            self.published.append(issued)
        return status


class RouteAcceptance(unittest.TestCase):
    def setUp(self):
        self.h = Harness()

    def check(self, policy, body, expected, attempts, **auth):
        self.h.tried.clear()
        self.assertEqual(self.h.submit(policy, body, **auth), expected)
        self.assertEqual(self.h.tried, attempts)

    def test_without_split_entire_path_keeps_old_auth_even_for_new_roots(self):
        for body in ({}, {"store": False}, {"previous_response_id": OLD_ID}):
            self.check(Policy(), body, 200, [(OLD, body.get("previous_response_id"), OLD_ALICE, body.get("store", True))],
                       legacy=OLD_ALICE, channel=NEW_ALICE)
        self.check(Policy(), {}, 401, [(OLD, None, None, True)], channel=NEW_ALICE)

    def test_both_classifiers_preserve_parent_auth_and_one_writer(self):
        for policy in (SPLIT, replace(SPLIT, classifier="registry")):
            for store in (True, False):
                for parent, target, cred in ((None, NEW, NEW_ALICE), (OLD_ID, OLD, OLD_ALICE), (NEW_ID, NEW, NEW_ALICE)):
                    body = {"store": store}
                    if parent:
                        body["previous_response_id"] = parent
                    self.check(policy, body, 200, [(target, parent, cred, store)], legacy=OLD_ALICE, channel=NEW_ALICE)

    def test_no_credential_conversion_and_owner_denials_are_terminal(self):
        old = {"previous_response_id": OLD_ID}
        self.check(SPLIT, old, 401, [], channel=NEW_ALICE)
        self.check(SPLIT, {"previous_response_id": NEW_ID}, 401, [], legacy=OLD_ALICE)
        self.check(SPLIT, old, 404, [(OLD, OLD_ID, OLD_BOB, True)], legacy=OLD_BOB, channel=NEW_ALICE)
        for status in (401, 403, 404, 429, 503, 507):
            self.h.forced_status = status
            for parent, target, cred in ((OLD_ID, OLD, OLD_ALICE), (NEW_ID, NEW, NEW_BOB)):
                self.check(SPLIT, {"previous_response_id": parent}, status, [(target, parent, cred, True)],
                           legacy=OLD_ALICE, channel=NEW_BOB)

    def test_registry_requires_positive_unique_owner_never_miss_means_old(self):
        policy = replace(SPLIT, classifier="registry")
        for mapping, status in (({}, 404), ({OLD_ID: {OLD, NEW}}, 404), (None, 503)):
            self.h.registry = mapping
            self.check(policy, {"previous_response_id": OLD_ID}, status, [], legacy=OLD_ALICE, channel=NEW_ALICE)
        self.check(policy, {}, 503, [], legacy=OLD_ALICE, channel=NEW_ALICE)

    def test_registry_handles_new_issuance_later_branches_and_collisions(self):
        policy = replace(SPLIT, classifier="registry")
        self.h.registry = {OLD_ID: {OLD}}  # no candidate issuance records yet
        self.check(policy, {}, 200, [(NEW, None, NEW_ALICE, True)], channel=NEW_ALICE)
        fresh, = self.h.published
        for parent, target, cred in ((fresh, NEW, NEW_ALICE), (OLD_ID, OLD, OLD_ALICE)):
            self.check(policy, {"previous_response_id": parent}, 200, [(target, parent, cred, True)],
                       legacy=OLD_ALICE, channel=NEW_ALICE)
            child = self.h.published[-1]
            self.check(policy, {"previous_response_id": child, "store": False}, 200, [(target, child, cred, False)],
                       legacy=OLD_ALICE, channel=NEW_ALICE)
        self.h.serial = 0  # simulate a proposed ID being reused after a restart
        self.check(policy, {}, 503, [], channel=NEW_BOB)
        self.assertEqual(len(self.h.published), 3)
        self.assertIs(self.h.ids[NEW][fresh], NEW_ALICE)

    def test_rollback_pauses_first_turns_and_leaves_existing_roots_in_place(self):
        self.check(SPLIT, {}, 200, [(NEW, None, NEW_ALICE, True)], channel=NEW_ALICE)
        self.check(Policy(), {}, 503, [], legacy=OLD_ALICE)
        paused = replace(SPLIT, pause_first_turns=True)
        self.check(paused, {}, 503, [], legacy=OLD_ALICE, channel=NEW_ALICE)
        for parent, target, cred in ((OLD_ID, OLD, OLD_ALICE), (NEW_ID, NEW, NEW_ALICE)):
            self.check(paused, {"previous_response_id": parent}, 200, [(target, parent, cred, True)],
                       legacy=OLD_ALICE, channel=NEW_ALICE)
        for owners in (set(), {"stale-primary", "standby"}):
            self.h.writers[NEW] = owners
            self.check(paused, {"previous_response_id": NEW_ID}, 503, [], legacy=OLD_ALICE, channel=NEW_ALICE)

    def test_spoofed_or_ambiguous_routing_does_not_open_another_path(self):
        for parent in (UNKNOWN, "resp_native_example", "", [], 7):
            self.check(SPLIT, {"previous_response_id": parent}, 404, [], legacy=OLD_ALICE, channel=NEW_ALICE)
        forged = OLD_ID[:-1] + "f"
        self.check(SPLIT, {"previous_response_id": forged}, 404, [(OLD, forged, OLD_ALICE, True)], legacy=OLD_ALICE)
        for field in ("conversation", "previous_input_messages", "background", "prompt"):
            self.check(SPLIT, {field: "fixture"}, 400, [], channel=NEW_ALICE)
        self.check(SPLIT, {}, 401, [], channel=NEW_ALICE, authenticated=False)

    def test_lost_guarantees_pause_after_split_even_for_a_first_turn(self):
        for failed in (replace(SPLIT, authenticated_l7=False), replace(SPLIT, writer_fenced=False),
                       replace(SPLIT, original_auth_path=False), replace(SPLIT, classifier="unverified")):
            for body in ({}, {"previous_response_id": NEW_ID}):
                self.check(failed, body, 503, [], legacy=OLD_ALICE, channel=NEW_ALICE)


if __name__ == "__main__":
    unittest.main()
