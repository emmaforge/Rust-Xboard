"""Tests for tools/migrate/export_mysql.py (WS2 step 2).

Synthetic data only -- every fixture row is fake. The tests run the
transformer as a subprocess on concatenated fixture dumps and validate the
output bundle against the v2 spec (docs/migration-bundle.md).

Run:  python3 -m unittest discover -s tools/migrate/tests -v
from the repo root.
"""

import hashlib
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from datetime import datetime, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import export_mysql as em  # noqa: E402

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
SCRIPT = HERE.parent / "export_mysql.py"

RETENTION_ALL = [
    "--stat-days", "0",
    "--audit-log-days", "0",
    "--mail-log-days", "0",
    "--load-history-days", "0",
]

CST = ZoneInfo("Asia/Shanghai")


def cst_unix(datestr: str) -> int:
    return int(datetime.strptime(datestr, "%Y-%m-%d %H:%M:%S")
               .replace(tzinfo=CST).timestamp())


def utc_unix(datestr: str) -> int:
    """UTC epoch for a datetime string — the correct reading for a
    MySQL TIMESTAMP column (mysqldump prints TIMESTAMP in UTC)."""
    return int(datetime.strptime(datestr, "%Y-%m-%d %H:%M:%S")
               .replace(tzinfo=timezone.utc).timestamp())


class ExportCase(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def build_dump(self, *fixture_names, extra_sql=""):
        parts = []
        for name in fixture_names:
            parts.append((FIXTURES / name).read_text(encoding="utf-8"))
        if extra_sql:
            parts.append(extra_sql)
        dump = self.tmp / "dump.sql"
        dump.write_text("\n".join(parts), encoding="utf-8")
        return dump

    def write_dump(self, text):
        """Write raw dump SQL (for standalone dumps, not fixtures)."""
        dump = self.tmp / "dump.sql"
        dump.write_text(text, encoding="utf-8")
        return dump

    def run_raw_ok(self, dump_text, extra_args=None, retention_all=True,
                   out_name="bundle"):
        """Like run_ok but the dump is raw SQL text, not fixture names."""
        dump = self.write_dump(dump_text)
        proc, out = self.run_export(dump, out_name, extra_args,
                                    retention_all)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("self-check: OK", proc.stdout)
        self.last_proc = proc
        self.last_out = out
        return self.load_bundle(out)

    def run_export(self, dump, out_name="bundle", extra_args=None,
                   retention_all=True):
        out = self.tmp / out_name
        cmd = [sys.executable, str(SCRIPT), "--dump", str(dump),
               "--out", str(out), "--no-archive"]
        if retention_all:
            cmd += RETENTION_ALL
        if extra_args:
            cmd += extra_args
        proc = subprocess.run(cmd, capture_output=True, text=True)
        return proc, out

    def load_bundle(self, out):
        manifest = json.loads((out / "manifest.json").read_text())
        bundle = json.loads((out / "bundle.json").read_text())
        records: dict[str, list] = {}
        for f in manifest["files"]:
            if not f["path"].endswith(".jsonl"):
                continue
            kind = f["kind"]
            rows = []
            for line in (out / f["path"]).read_text(
                    encoding="utf-8").splitlines():
                rows.append(json.loads(line))
            records.setdefault(kind, []).extend(rows)
        quarantine = records.pop("quarantine", [])
        return manifest, bundle, records, quarantine

    def run_ok(self, *fixtures, extra_sql="", extra_args=None,
               retention_all=True, out_name="bundle"):
        dump = self.build_dump(*fixtures, extra_sql=extra_sql)
        proc, out = self.run_export(dump, out_name, extra_args,
                                    retention_all)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("self-check: OK", proc.stdout)
        self.last_proc = proc
        self.last_out = out
        return self.load_bundle(out)


# ---------------------------------------------------------------------------
# Parser unit tests
# ---------------------------------------------------------------------------

class TestParser(unittest.TestCase):
    def test_unescape(self):
        self.assertEqual(em.unescape_mysql_string("a\\'b\\\\c\\nd"),
                         "a'b\\c\nd")
        self.assertEqual(em.unescape_mysql_string("\\0\\b\\r\\t\\Z"),
                         "\0\b\r\t\x1a")
        self.assertEqual(em.unescape_mysql_string("\\%"), "%")

    def test_parse_literal(self):
        self.assertIsNone(em.parse_mysql_literal("NULL"))
        self.assertEqual(em.parse_mysql_literal("123"), 123)
        self.assertEqual(em.parse_mysql_literal("-45"), -45)
        self.assertEqual(em.parse_mysql_literal("1.50"),
                         em.Decimal("1.50"))
        self.assertEqual(em.parse_mysql_literal("'x'"), "x")
        self.assertEqual(em.parse_mysql_literal("0x4142"), b"AB")

    def test_split_tuples_with_quoted_commas(self):
        text = "(1,'a,b',(2)),(2,'it\\'s',NULL)"
        tuples = list(em._split_tuples(text))
        self.assertEqual(len(tuples), 2)
        self.assertEqual(em._split_values(tuples[0]),
                         ["1", "'a,b'", "(2)"])
        self.assertEqual(em._split_values(tuples[1]),
                         ["2", "'it\\'s'", "NULL"])

    def test_create_table_parse(self):
        stmt = ("CREATE TABLE `v2_plan` (`id` int NOT NULL, `name` "
                "varchar(255), `tags` json DEFAULT NULL, PRIMARY KEY (`id`)) "
                "ENGINE=InnoDB")
        table, cols = em._parse_create_table(stmt)
        self.assertEqual(table, "v2_plan")
        self.assertEqual([c for c, _ in cols], ["id", "name", "tags"])

    def test_insert_without_column_list_uses_create_table(self):
        dump = (
            "CREATE TABLE `t` (`id` int, `name` varchar(10));\n"
            "INSERT INTO `t` VALUES (1,'x'),(2,'y');\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dump.sql"
            path.write_text(dump, encoding="utf-8")
            parser = em.DumpParser(path, em.Report())
            rows = [r for ev in parser.iter_events({"t"})
                    if ev[0] == "rows" for r in [ev[2]]]
            self.assertEqual(rows, [{"id": 1, "name": "x"},
                                    {"id": 2, "name": "y"}])

    def test_dump_without_create_table_is_rejected(self):
        dump = "INSERT INTO `v2_plan` VALUES (1,1,100,'x');\n"
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dump.sql"
            path.write_text(dump, encoding="utf-8")
            parser = em.DumpParser(path, em.Report())
            with self.assertRaises(em.DumpError):
                list(parser.iter_events({"v2_plan"}))

    def test_multiline_and_comment_lines(self):
        dump = (
            "-- comment\n"
            "/* comment */\n"
            "SET NAMES utf8mb4;\n"
            "CREATE TABLE `t` (`id` int, `v` text);\n"
            "INSERT INTO `t` (`id`, `v`) VALUES\n"
            "(1,'one'),\n"
            "(2,'two');\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dump.sql"
            path.write_text(dump, encoding="utf-8")
            parser = em.DumpParser(path, em.Report())
            rows = [ev[2] for ev in parser.iter_events({"t"})
                    if ev[0] == "rows"]
            self.assertEqual(len(rows), 2)
            self.assertEqual(rows[1], {"id": 2, "v": "two"})

    def test_multiline_guide_retains_drop_table_text(self):
        # SQL-looking words in an ordinary article belong to the string,
        # while actual outer DROP statements remain ignored.
        for newline in ("\n", "\r\n"):
            with self.subTest(newline=repr(newline)):
                article = newline.join([
                    "First line",
                    "DROP TABLE examples are a topic in this guide",
                    "Last line",
                ])
                dump = newline.join([
                    "DROP TABLE IF EXISTS `t`;",
                    "CREATE TABLE `t` (`id` int, `v` text);",
                    f"INSERT INTO `t` VALUES (1,'{article}');",
                    "DROP TABLE IF EXISTS `old_notes`;",
                    "INSERT INTO `t` VALUES (2,'Following record');",
                    "",
                ])
                with tempfile.TemporaryDirectory() as tmp:
                    path = Path(tmp) / "guide.sql"
                    path.write_bytes(dump.encode("utf-8"))
                    parser = em.DumpParser(path, em.Report())
                    rows = [ev[2] for ev in parser.iter_events({"t"})
                            if ev[0] == "rows"]
                    self.assertEqual(rows, [
                        {"id": 1, "v": article},
                        {"id": 2, "v": "Following record"},
                    ])


# ---------------------------------------------------------------------------
# v1 kinds
# ---------------------------------------------------------------------------

class TestV1Kinds(ExportCase):
    def test_v1_kinds(self):
        manifest, bundle, recs, quar = self.run_ok("v1_kinds.sql")
        # settings: keys lowercased, secrets verbatim, meta preserved
        self.assertEqual(bundle["settings"]["app_name"], "Test Panel")
        self.assertEqual(bundle["settings"]["server_token"], "tok-abc123")
        self.assertIsNone(bundle["settings"]["null_value"])
        self.assertEqual(bundle["settings"]["upper_name"], "y")
        self.assertEqual(bundle["settings_meta"]["app_name"],
                         {"group": "general", "type": "site"})
        self.assertNotIn("null_value", bundle["settings_meta"])
        # groups
        self.assertEqual([g["id"] for g in bundle["server_groups"]], [1, 2])
        # routes: bad JSON match -> []
        routes = {r["id"]: r for r in bundle["server_routes"]}
        self.assertEqual(routes[1]["match"], [{"domain": "example.com"}])
        self.assertEqual(routes[2]["match"], [])
        self.assertIn("bad_json_match", manifest["warnings"])
        # machines
        machines = {m["id"]: m for m in bundle["server_machines"]}
        self.assertEqual(machines[1]["load_status"], {"cpu": 12.5})
        self.assertFalse(machines[2]["is_active"])
        # plans: hidden plan preserved exactly; dangling group quarantined
        plans = {p["id"]: p for p in bundle["plans"]}
        self.assertEqual(set(plans), {1, 2, 3})
        self.assertFalse(plans[2]["show"])
        self.assertFalse(plans[2]["sell"])
        self.assertEqual(plans[2]["capacity_limit"], 0)
        self.assertEqual(plans[1]["transfer_enable"], 100)  # GB, passthrough
        self.assertEqual(plans[1]["tags"], ["fast"])
        self.assertEqual(plans[1]["reset_traffic_method"], 1)
        self.assertEqual(plans[3]["tags"], [])
        self.assertEqual(
            [q["source_id"] for q in quar
             if q["kind"] == "plans"], [4])
        # servers
        servers = {s["id"]: s for s in bundle["servers"]}
        self.assertEqual(set(servers), {1, 2, 3, 4})
        self.assertEqual(servers[1]["type"], "vless")  # lowercased
        self.assertEqual(servers[1]["group_ids"], [3])  # scalar wrapped
        self.assertEqual(servers[1]["rate"], "1.50")
        self.assertEqual(servers[1]["machine_id"], 1)
        self.assertFalse(servers[2]["enabled"])  # disabled node stays off
        self.assertEqual(servers[2]["parent_id"], 1)
        self.assertEqual(servers[3]["machine_id"], 999)  # importer nulls
        self.assertIsNone(servers[4]["created_at"])  # zero date -> null
        self.assertIn("zero_date", manifest["warnings"])
        self.assertEqual(
            [q["source_id"] for q in quar if q["kind"] == "servers"], [5])
        # users
        users = {u["id"]: u for u in recs["users"] if "id" in u}
        self.assertEqual(set(users), {10, 11, 12, 16, 17})
        u10 = users[10]
        self.assertEqual(u10["email"], "Alice@Example.com")
        self.assertEqual(u10["password_algo"], "md5")
        self.assertEqual(u10["last_login_ip"], 3232235521)  # ip2long int
        self.assertEqual(u10["last_online_at"], utc_unix("2023-11-14 22:13:20"))
        self.assertEqual(u10["next_reset_at"], 1702592000)
        self.assertEqual(u10["reset_count"], 2)
        self.assertEqual(u10["discount"], 90)
        self.assertEqual(u10["commission_rate"], 10)
        self.assertTrue(u10["commission_auto_check"])
        self.assertEqual(u10["expired_at"], None)  # 0 -> null
        self.assertEqual(users[11]["invite_user_id"], 10)
        self.assertEqual(users[11]["parent_id"], 10)  # drift column present
        self.assertEqual(users[12]["password_salt"], "somesalt")
        # duplicate uuid / token regenerated, not reused
        self.assertNotEqual(users[16]["uuid"], users[10]["uuid"])
        self.assertNotEqual(users[17]["token"], users[10]["token"])
        self.assertEqual(len(manifest["rewrites"]["user_uuids"]), 1)
        self.assertEqual(len(manifest["rewrites"]["user_tokens"]), 1)
        # user without a legacy id: no id key, counted
        noid = [u for u in recs["users"] if "id" not in u]
        self.assertEqual(len(noid), 1)
        self.assertEqual(noid[0]["email"], "noid@example.com")
        self.assertEqual(manifest["extra_counts"]["users_without_id"], 1)
        # quarantined users: dup email (case-insensitive), empty email,
        # empty password
        q_users = {q["source_id"]: q["reason"] for q in quar
                   if q["kind"] == "users"}
        self.assertEqual(q_users[14], "duplicate_email")
        self.assertEqual(q_users[15], "empty_email")
        self.assertEqual(q_users[18], "missing_password")
        # counts reconcile
        k = manifest["kinds"]["users"]
        self.assertEqual(k["source"], k["exported"] + k["quarantined"]
                         + k["dropped_retention"] + k["dropped_other"])


# ---------------------------------------------------------------------------
# Orders / payments / coupons
# ---------------------------------------------------------------------------

class TestOrdersPaymentsCoupons(ExportCase):
    def test_orders(self):
        manifest, bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", "payments_coupons.sql", "orders.sql")
        orders = {o["id"]: o for o in recs["orders"]}
        self.assertEqual(set(orders), {100, 101, 102, 106, 107})
        self.assertEqual(orders[100]["period"], "monthly")  # legacy -> canon
        self.assertEqual(orders[100]["surplus_order_ids"], [101, 102])
        self.assertEqual(orders[100]["trade_no"], "T100")
        # orphan plan: preserved, flagged for the sentinel
        self.assertEqual(orders[101]["plan_id"], 999)
        self.assertEqual(manifest["orphans"]["orders_missing_plan"],
                         [{"order_id": 101, "missing_plan_id": 999}])
        # duplicate callback_no rewritten (m2 rule)
        self.assertEqual(orders[102]["callback_no"], "CB1-dup-102")
        self.assertEqual(
            manifest["rewrites"]["callback_nos"],
            [{"id": 102, "old": "CB1", "new": "CB1-dup-102"}])
        # duplicate trade_no rewritten
        self.assertEqual(orders[106]["trade_no"], "T100-dup-106")
        # dangling nullable FKs preserved (importer nulls + counts)
        self.assertEqual(orders[106]["coupon_id"], 999)
        self.assertEqual(orders[106]["payment_id"], 999)
        self.assertEqual(orders[107]["invite_user_id"], 999)
        self.assertEqual(orders[107]["payment_id"], 999)
        q_orders = {q["source_id"]: q["reason"] for q in quar
                    if q["kind"] == "orders"}
        self.assertEqual(q_orders[103], "dangling_user_id")
        self.assertEqual(q_orders[104], "unknown_period")
        self.assertEqual(q_orders[105], "unknown_order_type")
        # payments
        payments = {p["id"]: p for p in bundle["payments"]}
        self.assertEqual(set(payments), {1, 2})
        self.assertEqual(payments[1]["handling_fee_percent"], 2.5)
        self.assertEqual(payments[1]["handling_fee_percent_bps"], 250)
        self.assertEqual(payments[1]["config"], {"api_key": "sk_live_xxx"})
        self.assertIsNone(payments[2]["uuid"])  # empty -> importer regen
        self.assertEqual(payments[2]["config"], "not json")  # verbatim
        self.assertEqual(
            [q["source_id"] for q in quar if q["kind"] == "payments"], [3])
        # coupons
        coupons = {c["id"]: c for c in bundle["coupons"]}
        self.assertEqual(set(coupons), {1, 2, 3, 5, 6})
        self.assertEqual(coupons[2]["code"], "SAVE10-dup-2")
        self.assertEqual(
            manifest["rewrites"]["coupon_codes"],
            [{"id": 2, "old": "SAVE10", "new": "SAVE10-dup-2"}])
        self.assertEqual(coupons[1]["limit_plan_ids"], [1, 2])
        self.assertEqual(coupons[1]["limit_period"], ["monthly", "yearly"])
        self.assertEqual(coupons[3]["limit_plan_ids"], [])
        self.assertEqual(coupons[5]["limit_period"], ["monthly"])
        self.assertIsNone(coupons[6]["started_at"])  # 0 -> null (NOW() fb)
        self.assertEqual(
            [q["source_id"] for q in quar if q["kind"] == "coupons"], [4])

    def test_quarantined_orders_do_not_declare_orphan_plans(self):
        dump = self.build_dump("v1_kinds.sql", "payments_coupons.sql", "orders.sql")
        sql = dump.read_text(encoding="utf-8")
        sql = sql.replace("(104,NULL,10,1,NULL,NULL,1,'weird_period'",
                          "(104,NULL,10,998,NULL,NULL,1,'weird_period'")
        sql = sql.replace("(102,NULL,10,1,NULL,1,1,'monthly','T102','CB1',1000",
                          "(102,NULL,10,997,NULL,1,1,'monthly','T102','CB1',-1000")
        manifest, _, recs, quarantine = self.run_raw_ok(sql)
        orders = {o["id"]: o for o in recs["orders"]}
        self.assertEqual(set(orders), {100, 101, 106, 107})
        self.assertEqual(orders[100]["total_amount"], 1000)
        self.assertEqual(orders[101]["plan_id"], 999)
        reasons = {q["source_id"]: q["reason"] for q in quarantine
                   if q["kind"] == "orders"}
        self.assertEqual(reasons[104], "unknown_period")
        self.assertEqual(reasons[102], "negative_total_amount")
        self.assertEqual(manifest["orphans"]["orders_missing_plan"],
                         [{"order_id": 101, "missing_plan_id": 999}])
        self.assertEqual(manifest["extra_counts"]["orders_orphan_plan"], 1)

    def test_resume_recomputes_orphan_plans_from_the_final_bundle(self):
        fixtures = ("v1_kinds.sql", "payments_coupons.sql", "orders.sql")
        dump = self.build_dump(*fixtures)
        proc, out = self.run_export(dump)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest, _, records, quarantine = self.load_bundle(out)
        old = [{"order_id": 101, "missing_plan_id": 999}]
        self.assertEqual(manifest["orphans"]["orders_missing_plan"], old)
        self.assertIn(104, {q["source_id"] for q in quarantine})
        original_chunks = {f["path"]: (out / f["path"]).read_bytes()
                           for f in manifest["files"] if f["kind"] == "orders"}
        original_orders = {row["id"]: row for row in records["orders"]}
        # An older exporter could also list a quarantined order in the manifest.
        manifest["orphans"]["orders_missing_plan"].append(
            {"order_id": 104, "missing_plan_id": 998})
        manifest["extra_counts"]["orders_orphan_plan"] = 2
        (out / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")

        def resume(expected, added=()):
            proc, _ = self.run_export(dump, extra_args=["--resume", str(out)])
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("self-check: OK", proc.stdout)
            for name, data in original_chunks.items():
                self.assertEqual((out / name).read_bytes(), data)
            current, bundle, records, _ = self.load_bundle(out)
            orders = {row["id"]: row for row in records["orders"]}
            self.assertEqual(set(orders), set(original_orders) | set(added))
            self.assertEqual({oid: orders[oid] for oid in original_orders}, original_orders)
            report = json.loads((out / "report.json").read_text(encoding="utf-8"))
            for doc in (current, report):
                self.assertEqual(doc["orphans"]["orders_missing_plan"], expected)
                self.assertEqual(doc["extra_counts"].get("orders_orphan_plan"),
                                 len(expected) if expected else None)
            self.assertEqual([r["count"] for r in report["review"]
                              if r["code"] == "orphan_orders"],
                             [len(expected)] if expected else [])
            return bundle, orders

        order_sql = (FIXTURES / "orders.sql").read_text(encoding="utf-8").splitlines()
        order_insert = next(line for line in order_sql if line.startswith("INSERT INTO"))
        orphan_row = next(line for line in order_sql if line.startswith("(101,"))
        new_row = orphan_row.replace("(101,", "(108,", 1).replace(",999,", ",998,", 1)
        new_row = new_row.replace("'T101'", "'T108'").removesuffix(",") + ";"
        add_order = order_insert + "\n" + new_row

        plan_sql = (FIXTURES / "v1_kinds.sql").read_text(encoding="utf-8").splitlines()
        plan_insert = next(line for line in plan_sql if line.startswith("INSERT INTO `v2_plan`"))
        plan_row = next(line for line in plan_sql if line.startswith("(1,1,100,'Basic'"))
        plan_row = plan_row.removesuffix(",") + ";"
        add_old_plan = plan_insert + "\n" + plan_row.replace("(1,", "(999,", 1)
        add_new_plan = plan_insert + "\n" + plan_row.replace("(1,", "(998,", 1)
        new = [{"order_id": 108, "missing_plan_id": 998}]

        with self.subTest(phase="same dump"):
            resume(old)
        with self.subTest(phase="append an order"):
            self.build_dump(*fixtures, extra_sql=add_order)
            _, orders = resume(old + new, added=(108,))
            self.assertEqual(orders[108]["plan_id"], 998)
            self.assertEqual(orders[108]["total_amount"], 500)
        with self.subTest(phase="restore the original plan"):
            self.build_dump(*fixtures, extra_sql="\n".join((add_order, add_old_plan)))
            bundle, _ = resume(new, added=(108,))
            self.assertIn(999, {row["id"] for row in bundle["plans"]})
        with self.subTest(phase="restore both plans"):
            self.build_dump(*fixtures, extra_sql="\n".join((add_order, add_old_plan, add_new_plan)))
            bundle, _ = resume([], added=(108,))
            self.assertTrue({998, 999} <= {row["id"] for row in bundle["plans"]})

    def test_legacy_refund_amount_column(self):
        _m, _b, recs, _q = self.run_ok("v1_kinds.sql",
                                       "orders_legacy_refund.sql")
        order = recs["orders"][0]
        self.assertEqual(order["id"], 200)
        self.assertEqual(order["refund_amount"], 250)
        self.assertNotIn("surplus_credit", order)


# ---------------------------------------------------------------------------
# Gift cards / tickets / commission
# ---------------------------------------------------------------------------

class TestGiftTickets(ExportCase):
    def test_gift_tickets(self):
        manifest, bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", "gift_cards.sql", "tickets_commission.sql")
        templates = {t["id"]: t for t in bundle["gift_card_templates"]}
        self.assertEqual(set(templates), {1, 3})
        self.assertEqual(templates[3]["admin_id"], 999)  # kept verbatim
        self.assertIn("dangling_admin_id", manifest["warnings"])
        codes = {c["id"]: c for c in recs["gift_card_codes"]}
        self.assertEqual(set(codes), {1, 2, 5})
        self.assertEqual(codes[5]["user_id"], 999)  # importer nulls
        usages = {u["id"]: u for u in recs["gift_card_usages"]}
        self.assertEqual(set(usages), {1, 3})
        self.assertEqual(usages[1]["multiplier_bps"], 15000)
        self.assertEqual(usages[1]["multiplier_applied"], 1.5)
        self.assertEqual(usages[1]["plan_id_at_use"], 999)  # snapshot kept
        self.assertEqual(usages[3]["invite_user_id"], 999)
        self.assertEqual(usages[3]["multiplier_bps"], 20000)
        tickets = {t["id"]: t for t in recs["tickets"]}
        self.assertEqual(set(tickets), {1, 2})
        self.assertEqual(tickets[2]["last_reply_user_id"], 999)
        messages = {m["id"]: m for m in recs["ticket_messages"]}
        self.assertEqual(set(messages), {1, 2})
        self.assertNotIn("is_admin", messages[1])  # importer derives it
        commissions = {c["id"]: c for c in recs["commission_logs"]}
        self.assertEqual(set(commissions), {1, 2})
        self.assertIn("commission_legacy_duplicate", manifest["warnings"])
        invites = {i["id"]: i for i in bundle["invite_codes"]}
        self.assertEqual(set(invites), {1})
        self.assertTrue(invites[1]["status"])
        q = {(x["kind"], x["source_id"]): x["reason"] for x in quar}
        self.assertEqual(q[("gift_card_templates", 2)],
                         "unknown_template_type")
        self.assertEqual(q[("gift_card_codes", 3)], "dangling_template_id")
        self.assertEqual(q[("gift_card_codes", 4)], "duplicate_code")
        self.assertEqual(q[("gift_card_codes", 6)], "unknown_code_status")
        self.assertEqual(q[("gift_card_usages", 2)], "dangling_code_id")
        self.assertEqual(q[("tickets", 3)], "dangling_user_id")
        self.assertEqual(q[("tickets", 4)], "unknown_ticket_status")
        self.assertEqual(q[("ticket_messages", 3)], "dangling_ticket_id")
        self.assertEqual(q[("ticket_messages", 4)], "dangling_user_id")
        self.assertEqual(q[("commission_logs", 3)], "dangling_invite_user_id")
        self.assertEqual(q[("invite_codes", 2)], "duplicate_code")
        self.assertEqual(q[("invite_codes", 3)], "dangling_user_id")


# ---------------------------------------------------------------------------
# Content / stats
# ---------------------------------------------------------------------------

class TestContentStats(ExportCase):
    def test_content_stats(self):
        manifest, bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", "content.sql", "stats.sql")
        notices = {n["id"]: n for n in bundle["notices"]}
        self.assertEqual(notices[2]["tags"], [])
        knowledge = {k["id"]: k for k in bundle["knowledge"]}
        self.assertEqual(knowledge[2]["language"], "zh-Hans")
        self.assertEqual({t["id"] for t in bundle["mail_templates"]}, {1})
        subs = {t["id"]: t for t in bundle["subscribe_templates"]}
        self.assertIsNone(subs[2]["content"])
        resets = {r["id"]: r for r in recs["traffic_reset_logs"]}
        self.assertEqual(set(resets), {1})
        self.assertEqual(resets[1]["reset_time"],
                         utc_unix("2023-11-01 00:00:00"))
        tokens = {t["id"]: t for t in recs["access_tokens"]}
        self.assertEqual(set(tokens), {1, 4})
        self.assertEqual(tokens[1]["abilities"], ["*"])
        # D-M35: damaged abilities must not upgrade to full access.
        self.assertEqual(tokens[4]["abilities"], [])
        self.assertEqual(manifest["kinds"]["access_tokens"]["dropped_other"],
                         1)  # non-user tokenable_type
        stats = {s["id"]: s for s in recs["stats"]}
        self.assertEqual(set(stats), {1, 2})
        self.assertEqual(stats[1]["transfer_used_total"], 123456789)
        self.assertEqual(stats[2]["transfer_used_total"], 0)
        self.assertIn("stat_transfer_total_unparseable",
                      manifest["warnings"])
        su = {s["id"]: s for s in recs["stat_users"]}
        self.assertEqual(set(su), {1})
        self.assertEqual(su[1]["server_rate_bps"], 15000)
        self.assertEqual(su[1]["server_rate"], 1.5)
        ss = {s["id"]: s for s in recs["stat_servers"]}
        self.assertEqual(set(ss), {1})
        loads = {l["id"]: l for l in recs["machine_load_history"]}
        self.assertEqual(set(loads), {1, 2})
        self.assertEqual(loads[1]["cpu"], 23.5)
        self.assertEqual(loads[1]["cpu_bps"], 2350)
        self.assertEqual(loads[1]["net_in_speed"], 125000.5)
        self.assertEqual(loads[2]["cpu_bps"], 10000)  # clamped from 250%
        self.assertIn("cpu_bps_clamped", manifest["warnings"])
        q = {(x["kind"], x["source_id"]): x["reason"] for x in quar}
        self.assertEqual(q[("mail_templates", 2)], "duplicate_name")
        self.assertEqual(q[("traffic_reset_logs", 2)], "dangling_user_id")
        self.assertEqual(q[("traffic_reset_logs", 3)], "missing_reset_time")
        self.assertEqual(q[("access_tokens", 3)], "dangling_tokenable_id")
        self.assertEqual(q[("stats", 3)], "unknown_record_type")
        self.assertEqual(q[("stat_users", 2)], "dangling_user_id")
        self.assertEqual(q[("stat_servers", 2)], "dangling_server_id")
        self.assertEqual(q[("machine_load_history", 3)],
                         "dangling_machine_id")


# ---------------------------------------------------------------------------
# Retention
# ---------------------------------------------------------------------------

class TestRetention(ExportCase):
    def dynamic_fixture(self):
        now = int(time.time())
        old = now - 100 * 86400
        mid = now - 40 * 86400
        recent = now - 10 * 86400
        return f"""
CREATE TABLE `v2_mail_log` (
  `id` int NOT NULL AUTO_INCREMENT, `email` varchar(64) NOT NULL,
  `subject` varchar(255) NOT NULL, `template_name` varchar(64) NOT NULL,
  `error` text, `created_at` int NOT NULL, `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_mail_log` (`id`, `email`, `subject`, `template_name`, `error`, `created_at`, `updated_at`) VALUES
(1,'a@example.com','old','welcome',NULL,{old},{old}),
(2,'b@example.com','recent','welcome',NULL,{recent},{recent});
CREATE TABLE `v2_admin_audit_log` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT, `admin_id` bigint unsigned NOT NULL,
  `action` varchar(64) NOT NULL, `method` varchar(10) NOT NULL,
  `uri` varchar(512) NOT NULL, `request_data` text, `ip` varchar(128) DEFAULT NULL,
  `created_at` int unsigned NOT NULL, `updated_at` int unsigned NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_admin_audit_log` (`id`, `admin_id`, `action`, `method`, `uri`, `request_data`, `ip`, `created_at`, `updated_at`) VALUES
(1,10,'user.update','POST','/admin/user','{{"id":10}}','127.0.0.1',{old},{old}),
(2,10,'user.update','POST','/admin/user','bad json','127.0.0.1',{recent},{recent}),
(3,999,'user.update','POST','/admin/user',NULL,'127.0.0.1',{recent},{recent});
INSERT INTO `v2_stat_user` (`id`, `user_id`, `server_rate`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(10,10,1.00,0,0,'d',{now - 70 * 86400},{now},{now}),
(11,10,1.00,0,0,'d',{recent},{now},{now});
INSERT INTO `v2_stat_server` (`id`, `server_id`, `server_type`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(10,1,'vless',0,0,'d',{now - 70 * 86400},{now},{now}),
(11,1,'vless',0,0,'d',{recent},{now},{now});
INSERT INTO `v2_server_machine_load_history` (`id`, `machine_id`, `cpu`, `mem_total`, `mem_used`, `disk_total`, `disk_used`, `net_in_speed`, `net_out_speed`, `recorded_at`, `created_at`, `updated_at`) VALUES
(10,1,5.0,0,0,0,0,NULL,NULL,{now - 40 * 86400},'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(11,1,5.0,0,0,0,0,NULL,NULL,{recent},'2023-11-14 22:13:20','2023-11-14 22:13:20');
"""

    def test_retention_defaults(self):
        # Defaults = the original's own rules (R-M10, one definition):
        # mail logs keep all (never deleted upstream); stat_servers 2
        # calendar months; audit 3 calendar months; load history 24h
        # (heartbeat). EXCEPTION (user policy 2026-12-10): stat_users
        # keeps only the most recent 7 days of dump data, anchored at
        # the dump's latest record_at.
        # Fixture ages: old = now-100d, mid = now-40d, recent = now-10d;
        # stat rows at now-70d / now-10d; load rows at now-40d / now-10d
        # plus the 2023 rows from stats.sql.
        m, _b, recs, _q = self.run_ok(
            "v1_kinds.sql", "stats.sql",
            extra_sql=self.dynamic_fixture(), retention_all=False)
        self.assertEqual({r["id"] for r in recs["mail_logs"]}, {1, 2})
        # Every load-history row is older than 24h, so the kind exports
        # nothing (no chunk file at all) and all 5 rows count as
        # dropped_retention (rows 1-3 from stats.sql, 10-11 from the
        # dynamic fixture; row 3's dangling machine never reaches the
        # transformer because retention filters first).
        self.assertNotIn("machine_load_history", recs)
        self.assertEqual(
            m["kinds"]["machine_load_history"]["exported"], 0)
        self.assertEqual(
            m["kinds"]["machine_load_history"]["dropped_retention"], 5)
        self.assertEqual({r["id"] for r in recs["admin_audit_logs"]},
                         {2, 3})
        self.assertEqual({r["id"] for r in recs["stat_users"]}, {11})
        self.assertEqual({r["id"] for r in recs["stat_servers"]}, {11})
        # The manifest carries the exact cutoff epochs (single source of
        # truth for importer + verifier) and the bundle.json hash.
        cutoffs = m["retention_cutoffs"]
        self.assertEqual(set(cutoffs),
                         {"stat_users", "stat_servers",
                          "admin_audit_logs", "machine_load_history",
                          "mail_logs"})  # mail_logs None = keep all
        # stat_users is dump-anchored (7 days back from the latest
        # record_at — here the retained row's record_at, which is the
        # max), stat_servers export-anchored (2 calendar months): they
        # no longer coincide.
        retained_su = recs["stat_users"]
        self.assertEqual(len(retained_su), 1)
        self.assertEqual(cutoffs["stat_users"],
                         retained_su[0]["record_at"] - 7 * 86400)
        self.assertNotEqual(cutoffs["stat_users"], cutoffs["stat_servers"])
        self.assertLess(cutoffs["admin_audit_logs"],
                        cutoffs["stat_users"])
        self.assertEqual(m["retention"]["stat_months"], 2)
        self.assertEqual(m["retention"]["stat_users_days"], 7)
        self.assertEqual(m["retention"]["audit_log_months"], 3)
        self.assertEqual(m["retention"]["load_history_hours"], 24)
        self.assertEqual(m["retention"]["overrides_days"], {})
        import hashlib
        bundle_sha = hashlib.sha256(
            (self.tmp / "bundle" / "bundle.json").read_bytes()).hexdigest()
        self.assertEqual(m["bundle_json_sha256"], bundle_sha)

    def test_sub_months_clamps(self):
        # Calendar-month subtraction, day-clamped like
        # sub_calendar_months in the importer
        # (crates/core/src/ops_cli.rs): Mar 31 - 1 month is Feb 28
        # (not PHP strtotime's Mar 3 overflow), Mar 31 - 2 months is
        # Jan 31, Jan 31 - 1 month is Dec 31.
        from datetime import datetime, timezone
        def epoch(y, mo, d):
            return int(datetime(y, mo, d, 12, tzinfo=timezone.utc)
                       .timestamp())
        self.assertEqual(em.sub_months(epoch(2026, 3, 31), 1),
                         epoch(2026, 2, 28))
        self.assertEqual(em.sub_months(epoch(2026, 3, 31), 2),
                         epoch(2026, 1, 31))
        self.assertEqual(em.sub_months(epoch(2026, 1, 31), 1),
                         epoch(2025, 12, 31))
        self.assertEqual(em.sub_months(epoch(2026, 5, 15), 2),
                         epoch(2026, 3, 15))

    def test_sub_months_uses_shanghai_wall_clock(self):
        # Month math is done on the Asia/Shanghai wall clock, not UTC:
        # Shanghai 2026-03-31 02:00 (= UTC 2026-03-30 18:00) minus 1
        # month is Shanghai 2026-02-28 02:00. The old UTC-basis code
        # gave 2026-02-28 18:00 UTC (= Shanghai 2026-03-01 02:00).
        from datetime import datetime
        from zoneinfo import ZoneInfo
        sh = ZoneInfo("Asia/Shanghai")

        def shanghai_epoch(y, mo, d, h=2):
            return int(datetime(y, mo, d, h, tzinfo=sh).timestamp())

        self.assertEqual(em.sub_months(shanghai_epoch(2026, 3, 31), 1),
                         shanghai_epoch(2026, 2, 28))
        # Leap year: Shanghai 2024-03-31 02:00 - 1 month = 2024-02-29.
        self.assertEqual(em.sub_months(shanghai_epoch(2024, 3, 31), 1),
                         shanghai_epoch(2024, 2, 29))
        # Midday is unchanged by the basis (UTC and Shanghai share the
        # day then): Shanghai 2026-03-31 12:00 - 1 month = 2026-02-28.
        self.assertEqual(em.sub_months(shanghai_epoch(2026, 3, 31, h=12), 1),
                         shanghai_epoch(2026, 2, 28, h=12))

    def test_retention_flags(self):
        _m, _b, recs, _q = self.run_ok(
            "v1_kinds.sql", "stats.sql",
            extra_sql=self.dynamic_fixture(),
            extra_args=["--mail-log-days", "90", "--load-history-days",
                        "30", "--stat-days", "0", "--audit-log-days", "0"],
            retention_all=False)
        self.assertEqual({r["id"] for r in recs["mail_logs"]}, {2})
        self.assertEqual({r["id"] for r in recs["machine_load_history"]},
                         {11})
        self.assertEqual({r["id"] for r in recs["stat_users"]}, {1, 10, 11})
        # audit row 2 has unparseable request_data -> kept verbatim
        audit = {r["id"]: r for r in recs["admin_audit_logs"]}
        self.assertEqual(audit[2]["request_data"], "bad json")
        self.assertEqual(audit[3]["admin_id"], 999)  # kept verbatim, no FK


# ---------------------------------------------------------------------------
# Edge cases / manifest / validate / resume / determinism
# ---------------------------------------------------------------------------

class TestEdgeAndManifest(ExportCase):
    def test_edge_cases(self):
        manifest, bundle, recs, quar = self.run_ok("edge_cases.sql")
        self.assertEqual(manifest["dropped_tables"]["v2_log"]["rows"], 2)
        self.assertEqual(
            manifest["dropped_tables"]["v2_log"]["min_created_at"],
            1600000000)
        self.assertEqual(
            manifest["dropped_tables"]["v2_log"]["max_created_at"],
            1700000000)
        self.assertEqual(manifest["skipped_tables"]["v2_plugins"]["rows"], 2)
        self.assertEqual(manifest["unmapped_tables"], {"v2_custom_thing": 1})
        self.assertEqual(manifest["kinds"]["notices"]["exported"], 0)
        self.assertEqual(manifest["kinds"]["knowledge"]["exported"], 0)
        self.assertEqual(quar, [])
        report = json.loads(
            (self.tmp / "bundle" / "report.json").read_text())
        self.assertTrue(any(r["code"] == "skipped_plugins"
                            for r in report["review"]))

    def test_no_parent_id_column(self):
        manifest, bundle, recs, _q = self.run_ok("no_parent_id_user.sql")
        user = recs["users"][0]
        self.assertNotIn("parent_id", user)
        self.assertNotIn("commission_auto_check", user)
        self.assertEqual(user["email"], "solo@example.com")
        self.assertTrue(any("parent_id" in n
                            for n in manifest["schema_notes"]))

    def test_telegram_id_nonpositive_not_duplicate(self):
        # D7-P1-1: telegram_id 0/-5 = unbound; two such users must
        # both export (nulled), not quarantine as duplicates.
        extra = (
            "INSERT INTO `v2_user` (`id`, `telegram_id`, `email`, "
            "`password`, `uuid`, `token`, `created_at`, `updated_at`) VALUES\n"
            "(11,0,'zero@example.com','x',"
            "'22222222-2222-4222-8222-222222222222',"
            "'b1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',1700000000,1700000000),\n"
            "(12,-5,'neg@example.com','x',"
            "'33333333-3333-4333-8333-333333333333',"
            "'c1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',1700000000,1700000000);\n"
        )
        manifest, _b, recs, quar = self.run_ok(
            "no_parent_id_user.sql", extra_sql=extra)
        emails = {u["email"]: u for u in recs["users"]}
        self.assertEqual(set(emails), {"solo@example.com",
                                       "zero@example.com",
                                       "neg@example.com"})
        self.assertIsNone(emails["zero@example.com"]["telegram_id"])
        self.assertIsNone(emails["neg@example.com"]["telegram_id"])
        self.assertEqual(quar, [])
        self.assertEqual(
            manifest["extra_counts"].get("telegram_id_nonpositive_nulled"), 2)

    def test_malformed_row_counted_not_misaligned(self):
        manifest, bundle, recs, quar = self.run_ok("malformed_row.sql")
        k = manifest["kinds"]["users"]
        self.assertEqual(k["source"], 2)
        self.assertEqual(k["exported"], 1)
        self.assertEqual(k["malformed"], 1)
        self.assertEqual(k["quarantined"], 0)
        self.assertEqual([u["email"] for u in recs["users"]],
                         ["good@example.com"])
        self.assertIn("row_shape_mismatch", manifest["warnings"])
        report = json.loads(
            (self.tmp / "bundle" / "report.json").read_text())
        self.assertTrue(any(r["code"] == "malformed_rows"
                            for r in report["review"]))
        self.assertEqual(quar, [])

    def test_manifest_hashes_and_counts(self):
        manifest, bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", "payments_coupons.sql", "orders.sql",
            "gift_cards.sql", "tickets_commission.sql", "content.sql",
            "stats.sql", extra_args=["--chunk-rows", "3"])
        # every listed file exists and its sha256 matches
        out = self.tmp / "bundle"
        for f in manifest["files"]:
            data = (out / f["path"]).read_bytes()
            self.assertEqual(hashlib.sha256(data).hexdigest(), f["sha256"])
        # counts reconcile per kind
        for kind, entry in manifest["kinds"].items():
            self.assertEqual(
                entry["source"],
                entry["exported"] + entry["quarantined"]
                + entry["dropped_retention"] + entry["dropped_other"]
                + entry.get("malformed", 0),
                kind)
        # chunking produced multiple files for users
        user_files = [f for f in manifest["files"]
                      if f["kind"] == "users"]
        self.assertGreater(len(user_files), 1)
        # validate mode passes on the produced bundle
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        # tampering is detected
        target = out / user_files[0]["path"]
        target.write_bytes(target.read_bytes() + b"\n{\"id\": 99999}\n")
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("sha256 mismatch", proc.stderr)

    def test_determinism(self):
        _m1, _b1, _r1, _q1 = self.run_ok("v1_kinds.sql", "orders.sql",
                                        out_name="bundle1")
        _m2, _b2, _r2, _q2 = self.run_ok("v1_kinds.sql", "orders.sql",
                                        out_name="bundle2")
        for name in ["bundle.json"]:
            self.assertEqual(
                (self.tmp / "bundle1" / name).read_bytes(),
                (self.tmp / "bundle2" / name).read_bytes())
        files1 = sorted(p.name for p in (self.tmp / "bundle1").glob("*.jsonl"))
        files2 = sorted(p.name for p in (self.tmp / "bundle2").glob("*.jsonl"))
        self.assertEqual(files1, files2)
        for name in files1:
            self.assertEqual(
                (self.tmp / "bundle1" / name).read_bytes(),
                (self.tmp / "bundle2" / name).read_bytes())

    def test_resume(self):
        dump_a = self.build_dump("v1_kinds.sql")
        proc, out = self.run_export(dump_a, "bundle")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest_a = json.loads((out / "manifest.json").read_text())
        old_hashes = {f["path"]: f["sha256"]
                      for f in manifest_a["files"]}
        # Delta dump: same data + one new user and one new server.
        delta = """
INSERT INTO `v2_user` (`id`, `invite_user_id`, `parent_id`, `telegram_id`, `email`, `password`, `password_algo`, `password_salt`, `balance`, `discount`, `commission_type`, `commission_rate`, `commission_auto_check`, `commission_balance`, `t`, `u`, `d`, `transfer_enable`, `banned`, `is_admin`, `is_staff`, `last_login_at`, `last_login_ip`, `uuid`, `group_id`, `plan_id`, `speed_limit`, `device_limit`, `online_count`, `last_online_at`, `remind_expire`, `remind_traffic`, `token`, `expired_at`, `next_reset_at`, `last_reset_at`, `reset_count`, `remarks`, `created_at`, `updated_at`) VALUES
(20,NULL,NULL,NULL,'new@example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'99999999-9999-4999-8999-999999999999',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'c1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',0,NULL,NULL,0,NULL,1700000000,1700000000);
INSERT INTO `v2_server` (`id`, `type`, `code`, `parent_id`, `machine_id`, `group_ids`, `route_ids`, `name`, `rate`, `rate_time_enable`, `rate_time_ranges`, `transfer_enable`, `u`, `d`, `tags`, `excludes`, `ips`, `host`, `port`, `server_port`, `protocol_settings`, `custom_outbounds`, `custom_routes`, `cert_config`, `show`, `enabled`, `sort`, `created_at`, `updated_at`) VALUES
(6,'vless','6',NULL,NULL,'[]','[]','node-new',1.00,0,NULL,NULL,0,0,'[]',NULL,NULL,'node6.example.com','443',10006,'{}',NULL,NULL,NULL,1,1,6,'2023-11-14 22:13:20','2023-11-14 22:13:20');
"""
        dump_b = self.build_dump("v1_kinds.sql", extra_sql=delta)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump_b),
             "--out", str(out), "--resume", str(out), "--no-archive"]
            + RETENTION_ALL, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        # R-L29: resuming against a DIFFERENT dump warns loudly —
        # resume is id-based, changed rows are NOT re-exported — and
        # the manifest records it.
        self.assertIn("WARNING: --resume against a DIFFERENT dump file",
                      proc.stderr)
        manifest_b = json.loads((out / "manifest.json").read_text())
        self.assertIsNotNone(manifest_b["resumed_from"])
        self.assertTrue(
            manifest_b["resumed_from"]["dump_sha256_changed"])
        # latest_run tallies reconcile against the new dump
        for kind, entry in manifest_b["kinds"].items():
            lr = entry.get("latest_run")
            if lr is None:
                continue
            self.assertEqual(
                lr["source"],
                lr["exported"] + lr["quarantined"]
                + lr["dropped_retention"] + lr["dropped_other"]
                + lr["malformed"] + lr["resumed"],
                kind)
        # the no-id user was not duplicated by the resume (fingerprint)
        noid = [u for u in self.load_bundle(out)[2]["users"]
                if "id" not in u]
        self.assertEqual(len(noid), 1)
        # old chunk files untouched
        for path, sha in old_hashes.items():
            self.assertEqual(
                hashlib.sha256((out / path).read_bytes()).hexdigest(), sha)
        # counts grew by exactly the delta
        self.assertEqual(
            manifest_b["kinds"]["users"]["exported"],
            manifest_a["kinds"]["users"]["exported"] + 1)
        self.assertEqual(
            manifest_b["kinds"]["servers"]["exported"],
            manifest_a["kinds"]["servers"]["exported"] + 1)
        # new rows are present in the bundle
        _m, bundle_b, recs, _q = self.load_bundle(out)
        self.assertIn(20, [u.get("id") for u in recs["users"]])
        self.assertIn(6, [s["id"] for s in bundle_b["servers"]])
        # re-running the same resume adds nothing (idempotent) and
        # does NOT warn — the dump is the same file the manifest
        # already records.
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump_b),
             "--out", str(out), "--resume", str(out), "--no-archive"]
            + RETENTION_ALL, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("WARNING: --resume against a DIFFERENT dump file",
                         proc.stderr)
        manifest_c = json.loads((out / "manifest.json").read_text())
        self.assertFalse(
            manifest_c["resumed_from"]["dump_sha256_changed"])
        self.assertEqual(manifest_c["kinds"]["users"]["exported"],
                         manifest_b["kinds"]["users"]["exported"])
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)


# ---------------------------------------------------------------------------
# Blocker fixes (comparison 2026-12-10: blockers 1/3/4/5, blocker-2
# 7-day retention, and the §7 extras)
# ---------------------------------------------------------------------------

class TestBlockerFixes(ExportCase):
    # Standalone dumps (no v1_kinds.sql): the exporter only needs the
    # tables a transform touches; the rest export 0 rows.

    PLAN_PRICES_DUMP = """
CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'A',1700000000,1700000000);
CREATE TABLE `v2_plan` (
  `id` int NOT NULL AUTO_INCREMENT,
  `group_id` int NOT NULL,
  `transfer_enable` int NOT NULL,
  `name` varchar(255) NOT NULL,
  `prices` text DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_plan` (`id`, `group_id`, `transfer_enable`, `name`, `prices`, `created_at`, `updated_at`) VALUES
(1,1,100,'p1','{"monthly":"8","quarterly":"24","half_yearly":"48","yearly":"96","two_yearly":null,"three_yearly":null,"onetime":null,"reset_traffic":"8"}',1700000000,1700000000),
(2,1,100,'p2','{"onetime":"49.9","monthly":null}',1700000000,1700000000),
(3,1,100,'p3',NULL,1700000000,1700000000),
(4,1,100,'p4','not json',1700000000,1700000000);
"""

    ADMIN_OVERRIDE_DUMP = """
CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'A',1700000000,1700000000);
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(255) NOT NULL,
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `is_admin`, `created_at`, `updated_at`) VALUES
(5,'old-admin@example.com','5d41402abc4b2a76b9719d911017c592',1,1700000000,1700000000),
(9,'second-admin@example.com','5d41402abc4b2a76b9719d911017c592',1,1700000000,1700000000),
(10,'user@example.com','5d41402abc4b2a76b9719d911017c592',0,1700000000,1700000000);
"""

    def test_plan_prices_decimal_to_cents(self):
        """Blocker-1: prices TEXT JSON (yuan decimals) -> integer cents,
        NEW period keys only, null periods omitted, unparseable counted."""
        manifest, bundle, recs, _quar = self.run_raw_ok(
            self.PLAN_PRICES_DUMP)
        plans = {p["id"]: p for p in bundle["plans"]}
        self.assertEqual(plans[1]["prices"], {
            "monthly": 800, "quarterly": 2400, "half_yearly": 4800,
            "yearly": 9600, "reset_traffic": 800})
        self.assertEqual(plans[2]["prices"], {"onetime": 4990})
        self.assertNotIn("prices", plans[3])  # NULL prices -> no key
        self.assertNotIn("prices", plans[4])  # unparseable -> no key
        src = manifest["kinds"]["plans"]["source_money"]
        self.assertEqual(src, {
            "prices.monthly": 800, "prices.quarterly": 2400,
            "prices.half_yearly": 4800, "prices.yearly": 9600,
            "prices.reset_traffic": 800, "prices.onetime": 4990})
        self.assertEqual(
            manifest["kinds"]["plans"]["source_money_unparseable"], 1)

    def test_access_token_backslash_spellings(self):
        """Blocker-3: both tokenable_type spellings are users; only a
        genuinely non-user type is dropped, and dropped rows are listed
        individually in the manifest (not just a total)."""
        extra = """
INSERT INTO `personal_access_tokens` (`id`, `tokenable_type`, `tokenable_id`, `name`, `token`, `abilities`, `last_used_at`, `expires_at`, `created_at`, `updated_at`) VALUES
(5,'AppModelsUser',10,'backslash-less','eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee','["*"]',NULL,NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(6,'AppModelsAdmin',10,'admin-type','ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff','["*"]',NULL,NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20');
"""
        manifest, _bundle, recs, _quar = self.run_ok(
            "v1_kinds.sql", "content.sql", extra_sql=extra)
        tokens = {t["id"]: t for t in recs["access_tokens"]}
        self.assertIn(5, tokens)  # mysqldump-stripped spelling exports
        self.assertEqual(tokens[5]["tokenable_type"],
                         "App\\Models\\User")  # canonical spelling
        self.assertNotIn(6, tokens)  # non-user type drops
        self.assertEqual(
            manifest["kinds"]["access_tokens"]["dropped_other"], 2)
        dropped = manifest["dropped_other_rows"]["access_tokens"]
        by_id = {d["id"]: d for d in dropped}
        self.assertEqual(by_id[2]["reason"], "non_user_tokenable_type")
        self.assertEqual(by_id[2]["tokenable_type"],
                         "App\\Models\\Admin")
        self.assertEqual(by_id[6]["reason"], "non_user_tokenable_type")
        self.assertEqual(by_id[6]["tokenable_type"], "AppModelsAdmin")

    def test_as_unix_timestamp_vs_datetime(self):
        """Blocker-4: TIMESTAMP columns parse as UTC (mysqldump prints
        them in UTC), DATETIME columns parse with --source-tz; unknown
        column type keeps the old source-tz behaviour."""
        args = em.build_arg_parser().parse_args(
            ["--dump", "x", "--out", "y"])
        ctx = em.Ctx(em.Opts(args), em.Report())
        ctx.schemas["t"] = {"created_at": "timestamp",
                            "updated_at": "datetime"}
        ctx.current_table = "t"
        self.assertEqual(
            em.as_unix("2023-11-14 22:13:20", ctx, 1, "created_at"),
            utc_unix("2023-11-14 22:13:20"))  # 1700000000
        self.assertEqual(
            em.as_unix("2023-11-14 22:13:20", ctx, 1, "updated_at"),
            cst_unix("2023-11-14 22:13:20"))  # 1699971200
        ctx.current_table = None  # no schema known -> source-tz
        self.assertEqual(
            em.as_unix("2023-11-14 22:13:20", ctx, 1, "created_at"),
            cst_unix("2023-11-14 22:13:20"))

    def test_timestamp_column_in_bundle(self):
        """Blocker-4 at bundle level: subscribe_templates.created_at is
        a TIMESTAMP column -> UTC, not Shanghai (+8h)."""
        _m, bundle, _recs, _quar = self.run_ok(
            "v1_kinds.sql", "content.sql")
        subs = {t["id"]: t for t in bundle["subscribe_templates"]}
        self.assertEqual(subs[1]["created_at"],
                         utc_unix("2023-11-14 22:13:20"))

    def test_subscribe_log_and_abuse(self):
        """User decision 2026-12-10 ("不要了"): subscribe fetch/abuse
        history is NOT migrated. The importer has no subscribe_logs /
        subscribe_abuse kinds, so exporting even one row aborts the
        import with "unknown kind" (first seen on the 2026-12-11
        fresh-dump production import). Both kinds still appear in the
        manifest with source counts and exported=0, so the verifier
        reconciles source == dropped_other."""
        extra = """
CREATE TABLE `v2_subscribe_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `ip` varchar(128) DEFAULT NULL,
  `ip_region` varchar(255) DEFAULT NULL,
  `user_agent` varchar(512) DEFAULT NULL,
  `token` varchar(32) NOT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_log` (`id`, `user_id`, `ip`, `ip_region`, `user_agent`, `token`, `created_at`) VALUES
(1,10,'1.2.3.4','CN','TestAgent/1.0','tok1234567890abcdef','2023-11-14 22:13:20'),
(2,999,'5.6.7.8',NULL,NULL,'tok9999999999999999','2023-11-14 22:13:20');
CREATE TABLE `v2_subscribe_abuse` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `unique_ip_count` int DEFAULT '0',
  `ip_list` json DEFAULT NULL,
  `action_taken` varchar(32) DEFAULT '',
  `details` text,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_abuse` (`id`, `user_id`, `unique_ip_count`, `ip_list`, `action_taken`, `details`, `created_at`) VALUES
(1,10,3,'["1.1.1.1","2.2.2.2"]','block','{"reason":"too many ips"}','2023-11-14 22:13:20');
"""
        manifest, _bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra)
        # No rows exported for either kind (no JSONL file at all).
        self.assertEqual(recs.get("subscribe_logs", []), [])
        self.assertEqual(recs.get("subscribe_abuse", []), [])
        for kind, source in (("subscribe_logs", 2),
                             ("subscribe_abuse", 1)):
            entry = manifest["kinds"][kind]
            self.assertEqual(entry["source"], source)
            self.assertEqual(entry["exported"], 0)
            self.assertEqual(entry["dropped_other"], source)
            self.assertEqual(entry["dropped_retention"], 0)
            self.assertEqual(entry["quarantined"], 0)
            self.assertEqual(entry["malformed"], 0)
        dropped = {
            (kind, d["id"]): d["reason"]
            for kind, rows in
            manifest["dropped_other_rows"].items()
            for d in rows
            if kind in ("subscribe_logs", "subscribe_abuse")
        }
        self.assertEqual(dropped, {
            ("subscribe_logs", 1): "user_decision_no_subscribe_history",
            ("subscribe_logs", 2): "user_decision_no_subscribe_history",
            ("subscribe_abuse", 1): "user_decision_no_subscribe_history",
        })
        self.assertFalse(
            [q for q in quar if q["kind"] in
             ("subscribe_logs", "subscribe_abuse")])

    def test_resume_drops_pre_decision_subscribe_files_and_counts(self):
        """BJ-L3: resuming a bundle first exported before the
        subscribe-drop decision must not carry its subscribe JSONL
        files/counts forward (the importer aborts on the unknown
        kind). The resumed manifest is exactly the fresh-export shape
        for both kinds and no subscribe chunk remains on disk."""
        extra = """
CREATE TABLE `v2_subscribe_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `ip` varchar(128) DEFAULT NULL,
  `ip_region` varchar(255) DEFAULT NULL,
  `user_agent` varchar(512) DEFAULT NULL,
  `token` varchar(32) NOT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_log` (`id`, `user_id`, `ip`, `ip_region`, `user_agent`, `token`, `created_at`) VALUES
(1,10,'1.2.3.4','CN','TestAgent/1.0','tok1234567890abcdef','2023-11-14 22:13:20'),
(2,999,'5.6.7.8',NULL,NULL,'tok9999999999999999','2023-11-14 22:13:20');
CREATE TABLE `v2_subscribe_abuse` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `unique_ip_count` int DEFAULT '0',
  `ip_list` json DEFAULT NULL,
  `action_taken` varchar(32) DEFAULT '',
  `details` text,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_abuse` (`id`, `user_id`, `unique_ip_count`, `ip_list`, `action_taken`, `details`, `created_at`) VALUES
(1,10,3,'["1.1.1.1","2.2.2.2"]','block','{"reason":"too many ips"}','2023-11-14 22:13:20');
"""
        _m, _b, _r, _q = self.run_ok("v1_kinds.sql", extra_sql=extra)
        out = self.last_out
        # Simulate the pre-decision bundle: subscribe chunk files on
        # disk (plus one stray unlisted chunk), manifest file entries
        # and exported counts carried in kinds.
        manifest = json.loads((out / "manifest.json").read_text())
        for kind, ids in (("subscribe_logs", [1, 2]),
                          ("subscribe_abuse", [1])):
            name = f"{kind}.000001.jsonl"
            data = "".join(
                json.dumps({"id": i, "user_id": 10}) + "\n" for i in ids)
            (out / name).write_text(data, encoding="utf-8")
            manifest["files"].append({
                "path": name, "kind": kind, "rows": len(ids),
                "sha256": hashlib.sha256(data.encode()).hexdigest(),
                "min_id": min(ids), "max_id": max(ids)})
            entry = manifest["kinds"][kind]
            entry.update({
                "source": len(ids), "exported": len(ids),
                "dropped_other": 0, "files": [name],
                "min_id": min(ids), "max_id": max(ids)})
        (out / "subscribe_logs.000002.jsonl").write_text(
            json.dumps({"id": 99, "user_id": 10}) + "\n",
            encoding="utf-8")
        (out / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        # Resume against a delta dump with one new row of each kind:
        # old ids (<= old max_id) and new ids alike must drop_other,
        # never count as resumed/exported.
        delta = """
INSERT INTO `v2_subscribe_log` (`id`, `user_id`, `ip`, `ip_region`, `user_agent`, `token`, `created_at`) VALUES
(3,10,'9.9.9.9','CN','TestAgent/2.0','tok3333333333333333','2023-11-15 22:13:20');
INSERT INTO `v2_subscribe_abuse` (`id`, `user_id`, `unique_ip_count`, `ip_list`, `action_taken`, `details`, `created_at`) VALUES
(2,11,4,'["3.3.3.3"]','block','{"reason":"too many ips"}','2023-11-15 22:13:20');
"""
        dump_b = self.build_dump("v1_kinds.sql", extra_sql=extra + delta)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump_b),
             "--out", str(out), "--resume", str(out), "--no-archive"]
            + RETENTION_ALL, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest, _bundle, recs, _quar = self.load_bundle(out)
        # No subscribe JSONL remains on disk or in the manifest.
        self.assertEqual(
            sorted(p.name for p in out.glob("subscribe_*.jsonl")), [])
        self.assertFalse(
            [f for f in manifest["files"]
             if f["kind"] in ("subscribe_logs", "subscribe_abuse")])
        self.assertEqual(recs.get("subscribe_logs", []), [])
        self.assertEqual(recs.get("subscribe_abuse", []), [])
        # Fresh-export shape: source == dropped_other, nothing carried.
        for kind, source, old_exported in (
                ("subscribe_logs", 3, 2), ("subscribe_abuse", 2, 1)):
            entry = manifest["kinds"][kind]
            self.assertEqual(entry["source"], source, kind)
            self.assertEqual(entry["exported"], 0, kind)
            self.assertEqual(entry["dropped_other"], source, kind)
            self.assertEqual(entry["resumed"], 0, kind)
            self.assertEqual(entry["quarantined"], 0, kind)
            self.assertEqual(entry["files"], [], kind)
            self.assertIsNone(entry["min_id"], kind)
            self.assertIsNone(entry["max_id"], kind)
            lr = entry["latest_run"]
            self.assertEqual(lr["source"], source, kind)
            self.assertEqual(lr["dropped_other"], source, kind)
            self.assertEqual(lr["exported"], 0, kind)
            self.assertEqual(lr["resumed"], 0, kind)
            # previous_kinds records the old rows as dropped, with no
            # file entries carried forward.
            prev = manifest["resumed_from"]["previous_kinds"][kind]
            self.assertEqual(prev["exported"], 0, kind)
            self.assertEqual(prev["dropped_other"], old_exported, kind)
            self.assertEqual(prev["files"], [], kind)
        # Per-row dropped_other accounting with the user-decision
        # reason, for old and new ids alike.
        dropped = {
            (kind, d["id"]): d["reason"]
            for kind, rows in manifest["dropped_other_rows"].items()
            for d in rows
            if kind in ("subscribe_logs", "subscribe_abuse")
        }
        self.assertEqual(dropped, {
            ("subscribe_logs", 1): "user_decision_no_subscribe_history",
            ("subscribe_logs", 2): "user_decision_no_subscribe_history",
            ("subscribe_logs", 3): "user_decision_no_subscribe_history",
            ("subscribe_abuse", 1): "user_decision_no_subscribe_history",
            ("subscribe_abuse", 2): "user_decision_no_subscribe_history",
        })
        # Every kind's latest_run tallies reconcile against the dump.
        for kind, entry in manifest["kinds"].items():
            lr = entry.get("latest_run")
            if lr is None:
                continue
            self.assertEqual(
                lr["source"],
                lr["exported"] + lr["quarantined"]
                + lr["dropped_retention"] + lr["dropped_other"]
                + lr["malformed"] + lr["resumed"] + lr["merged"],
                kind)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_resume_strips_subscribe_rows_from_quarantine_chunks(self):
        """BM-L3: subscribe-kind rows quarantined in a pre-decision
        bundle must not survive a resume inside the carried
        quarantine chunks (tokens included); counts/reasons stay
        consistent and previous_kinds folds them into dropped_other."""
        extra = """
CREATE TABLE `v2_subscribe_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `token` varchar(32) NOT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_log` (`id`, `user_id`, `token`, `created_at`) VALUES
(1,10,'tok1234567890abcdef','2023-11-14 22:13:20');
"""
        _m, _b, _r, _q = self.run_ok("v1_kinds.sql", extra_sql=extra)
        out = self.last_out
        manifest = json.loads((out / "manifest.json").read_text())
        # Simulate the pre-decision bundle's quarantine chunk: two
        # subscribe rows + one survivor, plus a stray unlisted chunk
        # holding only a subscribe row.
        rows = [
            {"kind": "subscribe_logs", "source_id": 1,
             "reason": "dangling_user",
             "row": {"id": 1, "user_id": 999,
                     "token": "tok1234567890abcdef"}},
            {"kind": "subscribe_abuse", "source_id": 1,
             "reason": "dangling_user",
             "row": {"id": 1, "user_id": 999}},
            {"kind": "users", "source_id": 7,
             "reason": "duplicate_email",
             "row": {"id": 7, "email": "dup@example.com"}},
        ]
        data = "".join(json.dumps(r) + "\n" for r in rows)
        (out / "quarantine.000099.jsonl").write_text(
            data, encoding="utf-8")
        manifest["files"].append({
            "path": "quarantine.000099.jsonl", "kind": "quarantine",
            "rows": 3,
            "sha256": hashlib.sha256(data.encode()).hexdigest(),
            "min_id": 1, "max_id": 7})
        stray = json.dumps(rows[0]) + "\n"
        (out / "quarantine.000100.jsonl").write_text(
            stray, encoding="utf-8")
        q = manifest["quarantine"]
        q["count"] = q.get("count", 0) + 3
        q["files"] = q.get("files", []) + ["quarantine.000099.jsonl"]
        reasons = dict(q.get("reasons") or {})
        reasons["dangling_user"] = reasons.get("dangling_user", 0) + 2
        reasons["duplicate_email"] = \
            reasons.get("duplicate_email", 0) + 1
        q["reasons"] = reasons
        for kind in ("subscribe_logs", "subscribe_abuse"):
            manifest["kinds"][kind]["quarantined"] = 1
        (out / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        dump = self.build_dump("v1_kinds.sql", extra_sql=extra)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump),
             "--out", str(out), "--resume", str(out), "--no-archive"]
            + RETENTION_ALL, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest, _bundle, _recs, quar = self.load_bundle(out)
        self.assertFalse(
            [r for r in quar if r["kind"] in
             ("subscribe_logs", "subscribe_abuse")])
        self.assertIn(7, [r["source_id"] for r in quar
                          if r["kind"] == "users"])
        self.assertFalse((out / "quarantine.000100.jsonl").exists())
        # No subscribe token anywhere left in the bundle directory.
        for p in out.iterdir():
            if p.is_file():
                self.assertNotIn(b"tok1234567890abcdef",
                                 p.read_bytes(), p.name)
        # Count/reasons consistent with the surviving rows.
        self.assertEqual(manifest["quarantine"]["count"], len(quar))
        self.assertEqual(
            sum(manifest["quarantine"]["reasons"].values()), len(quar))
        # previous_kinds: quarantined subscribe rows folded to dropped.
        for kind in ("subscribe_logs", "subscribe_abuse"):
            prev = manifest["resumed_from"]["previous_kinds"][kind]
            self.assertEqual(prev["quarantined"], 0, kind)
            self.assertGreaterEqual(prev["dropped_other"], 1, kind)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_resume_deletes_stray_quarantine_and_strips_subdir_chunk(self):
        """BP-L1/L2: stray quarantine chunks (mixed or misnamed) are
        deleted outright, and a listed chunk under a subdirectory is
        stripped like a root chunk; no unlisted chunk or subscribe
        token remains and counts stay consistent."""
        extra = """
CREATE TABLE `v2_subscribe_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `token` varchar(32) NOT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_subscribe_log` (`id`, `user_id`, `token`, `created_at`) VALUES
(1,10,'tok1234567890abcdef','2023-11-14 22:13:20');
"""
        _m, _b, _r, _q = self.run_ok("v1_kinds.sql", extra_sql=extra)
        out = self.last_out
        manifest = json.loads((out / "manifest.json").read_text())
        subscribe_row = {
            "kind": "subscribe_logs", "source_id": 1,
            "reason": "dangling_user",
            "row": {"id": 1, "user_id": 999,
                    "token": "tok1234567890abcdef"}}
        survivor_row = {
            "kind": "users", "source_id": 7,
            "reason": "duplicate_email",
            "row": {"id": 7, "email": "dup@example.com"}}
        listed = "".join(json.dumps(r) + "\n"
                         for r in (subscribe_row, survivor_row))
        (out / "sub").mkdir()
        (out / "sub" / "quarantine.000099.jsonl").write_text(
            listed, encoding="utf-8")
        manifest["files"].append({
            "path": "sub/quarantine.000099.jsonl", "kind": "quarantine",
            "rows": 2,
            "sha256": hashlib.sha256(listed.encode()).hexdigest(),
            "min_id": 1, "max_id": 7})
        # Stray mixed chunk (BP-L1) and misnamed stray (BP-L2b):
        # neither is listed, so neither was ever counted.
        (out / "quarantine.000100.jsonl").write_text(
            listed, encoding="utf-8")
        (out / "quarantine.jsonl").write_text(
            json.dumps(subscribe_row) + "\n", encoding="utf-8")
        q = manifest["quarantine"]
        q["count"] = q.get("count", 0) + 2
        q["files"] = q.get("files", []) + [
            "sub/quarantine.000099.jsonl"]
        reasons = dict(q.get("reasons") or {})
        reasons["dangling_user"] = reasons.get("dangling_user", 0) + 1
        reasons["duplicate_email"] = \
            reasons.get("duplicate_email", 0) + 1
        q["reasons"] = reasons
        manifest["kinds"]["subscribe_logs"]["quarantined"] = 1
        (out / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        dump = self.build_dump("v1_kinds.sql", extra_sql=extra)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump),
             "--out", str(out), "--resume", str(out), "--no-archive"]
            + RETENTION_ALL, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        # Loud about both stray deletions.
        self.assertIn("quarantine.000100.jsonl", proc.stderr)
        self.assertIn("deleted unlisted quarantine chunk "
                      "quarantine.jsonl", proc.stderr)
        self.assertFalse((out / "quarantine.000100.jsonl").exists())
        self.assertFalse((out / "quarantine.jsonl").exists())
        # Listed subdir chunk survives with only the non-subscribe row.
        self.assertTrue(
            (out / "sub" / "quarantine.000099.jsonl").is_file())
        manifest, _bundle, _recs, quar = self.load_bundle(out)
        self.assertFalse(
            [r for r in quar if r["kind"] in
             ("subscribe_logs", "subscribe_abuse")])
        self.assertIn(7, [r["source_id"] for r in quar
                          if r["kind"] == "users"])
        for p in out.rglob("*"):
            if p.is_file():
                self.assertNotIn(b"tok1234567890abcdef",
                                 p.read_bytes(), str(p))
        self.assertEqual(manifest["quarantine"]["count"], len(quar))
        self.assertEqual(
            sum(manifest["quarantine"]["reasons"].values()), len(quar))
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--validate", str(out)],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def _write_minimal_bundle(self, files, quarantine_count=0,
                              quarantine_files=None):
        """A hand-built bundle dir + manifest just complete enough
        for _load_resume / validate_bundle / _write_bundle_archive."""
        out = self.tmp / "bundle"
        out.mkdir(exist_ok=True)
        bundle_json = "{}\n"
        (out / "bundle.json").write_text(bundle_json, encoding="utf-8")
        manifest = {
            "bundle_format_version": em.BUNDLE_FORMAT_VERSION,
            "files": files,
            "kinds": {},
            "quarantine": {"count": quarantine_count,
                           "files": quarantine_files or [],
                           "reasons": {}},
            "bundle_json_sha256": hashlib.sha256(
                bundle_json.encode()).hexdigest(),
        }
        (out / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        (out / "report.json").write_text("{}\n", encoding="utf-8")
        return out, manifest

    @staticmethod
    def _chunk_entry(path, kind, data, ids):
        return {"path": path, "kind": kind,
                "rows": data.count("\n"),
                "sha256": hashlib.sha256(data.encode()).hexdigest(),
                "min_id": min(ids) if ids else None,
                "max_id": max(ids) if ids else None}

    def test_validate_flags_unlisted_strays_archive_allowlist(self):
        """BS-L1 root fix: stray shapes outside the root glob fail
        --validate loudly and never enter the archive; a normal
        bundle validates and archives exactly its listed files."""
        manifest, _b, _r, _q = self.run_ok("v1_kinds.sql")
        out = self.last_out
        ok, errors = em.validate_bundle(out)
        self.assertTrue(ok, errors)
        archive = self.tmp / "bundle.tar.gz"
        em._write_bundle_archive(out, manifest, archive)
        with tarfile.open(archive) as tar:
            members = sorted(tar.getnames())
        self.assertEqual(members, sorted(
            em._bundle_allowed_paths(manifest)))
        # Plant every stray shape BS-L1/BU-L3 named, token-bearing.
        token = b"tok1234567890abcdef"
        strays = [
            "sub/quarantine.000001.jsonl", "Quarantine.JSONL",
            "QUARANTINE.jsonl", "quarantine.000001.JSONL",
            ".quarantine.000001.jsonl", "quarantine.000001.jsonl.bak",
            "quarantine.000001.jsonl.gz", "subscribe_logs.jsonl",
            "sub/subscribe_logs.000001.jsonl",
        ]
        for rel in strays:
            p = out / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(token + b"\n")
        (out / "quarantine.000002.jsonl").mkdir()
        (out / "quarantine.000002.jsonl" / "inner.jsonl").write_bytes(
            token + b"\n")
        fifo = out / "quarantine.000003.jsonl"
        have_fifo = hasattr(os, "mkfifo")
        if have_fifo:
            os.mkfifo(fifo)
        ok, errors = em.validate_bundle(out)
        self.assertFalse(ok)
        joined = "\n".join(errors)
        for rel in strays + ["quarantine.000002.jsonl/inner.jsonl"]:
            self.assertIn(f"unlisted file in bundle directory: {rel}",
                          joined)
        if have_fifo:
            self.assertIn("unlisted file in bundle directory: "
                          "quarantine.000003.jsonl", joined)
        # The archive allowlist excludes every stray regardless.
        em._write_bundle_archive(out, manifest, archive)
        with tarfile.open(archive) as tar:
            self.assertEqual(sorted(tar.getnames()), members)
            for member in tar.getmembers():
                if member.isfile():
                    self.assertNotIn(
                        token, tar.extractfile(member).read(),
                        member.name)

    def test_resume_subscribe_sweep_protects_listed_other_kind(self):
        """BS-L2: misnamed stray subscribe chunks are deleted, a
        listed subdirectory subscribe chunk is deleted, but a file
        listed under another kind survives whatever its name."""
        users = json.dumps({"id": 1, "email": "a@example.com"}) + "\n"
        sub = json.dumps({"id": 1, "token": "tok"}) + "\n"
        files = [
            self._chunk_entry("subscribe_logs.000001.jsonl", "users",
                              users, [1]),
            self._chunk_entry("sub/subscribe_logs.000002.jsonl",
                              "subscribe_logs", sub, [1]),
        ]
        out, _manifest = self._write_minimal_bundle(files)
        (out / "subscribe_logs.000001.jsonl").write_text(
            users, encoding="utf-8")
        (out / "sub").mkdir()
        (out / "sub" / "subscribe_logs.000002.jsonl").write_text(
            sub, encoding="utf-8")
        (out / "subscribe_logs.jsonl").write_text(sub, encoding="utf-8")
        (out / "subscribe_abuseXYZ.jsonl").write_text(
            sub, encoding="utf-8")
        em._load_resume(out)
        # Listed other-kind file untouched; every subscribe stray /
        # listed subscribe chunk gone.
        self.assertEqual(
            (out / "subscribe_logs.000001.jsonl").read_text(), users)
        self.assertFalse((out / "subscribe_logs.jsonl").exists())
        self.assertFalse((out / "subscribe_abuseXYZ.jsonl").exists())
        self.assertFalse(
            (out / "sub" / "subscribe_logs.000002.jsonl").exists())

    def test_resume_quarantine_strip_replaces_links(self):
        """BS-L3: stripping a listed quarantine chunk replaces the
        path itself (temp + os.replace) — a symlink target (another
        listed chunk) and a hardlinked outside file are untouched,
        and the stripped chunk is a fresh 0600 regular file."""
        subscribe_row = {
            "kind": "subscribe_logs", "source_id": 1,
            "reason": "dangling_user",
            "row": {"id": 1, "token": "tok1234567890abcdef"}}
        survivor_row = {
            "kind": "users", "source_id": 7,
            "reason": "duplicate_email",
            "row": {"id": 7, "email": "dup@example.com"}}
        data = "".join(json.dumps(r) + "\n"
                       for r in (subscribe_row, survivor_row))
        # Symlink shape: quarantine chunk -> users chunk.
        files = [
            self._chunk_entry("quarantine.000001.jsonl", "quarantine",
                              data, [1, 7]),
            self._chunk_entry("users.000001.jsonl", "users", data,
                              [1, 7]),
        ]
        out, _m = self._write_minimal_bundle(
            files, quarantine_count=2,
            quarantine_files=["quarantine.000001.jsonl"])
        (out / "users.000001.jsonl").write_text(data, encoding="utf-8")
        os.symlink("users.000001.jsonl",
                   out / "quarantine.000001.jsonl")
        em._load_resume(out)
        self.assertEqual((out / "users.000001.jsonl").read_text(),
                         data)
        chunk = out / "quarantine.000001.jsonl"
        self.assertFalse(chunk.is_symlink())
        self.assertEqual(chunk.read_text(),
                         json.dumps(survivor_row) + "\n")
        self.assertEqual(chunk.stat().st_mode & 0o777, 0o600)
        # Hardlink shape: quarantine chunk hardlinked outside.
        out2 = self.tmp / "bundle2"
        out2.mkdir()
        outside = self.tmp / "outside.jsonl"
        outside.write_text(data, encoding="utf-8")
        os.link(outside, out2 / "quarantine.000001.jsonl")
        manifest = {
            "bundle_format_version": em.BUNDLE_FORMAT_VERSION,
            "files": [self._chunk_entry(
                "quarantine.000001.jsonl", "quarantine", data, [1, 7])],
            "kinds": {},
            "quarantine": {"count": 2,
                           "files": ["quarantine.000001.jsonl"],
                           "reasons": {}},
        }
        (out2 / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        em._load_resume(out2)
        self.assertEqual(outside.read_text(), data)
        chunk2 = out2 / "quarantine.000001.jsonl"
        self.assertEqual(chunk2.read_text(),
                         json.dumps(survivor_row) + "\n")
        self.assertNotEqual(chunk2.stat().st_ino,
                            outside.stat().st_ino)
        self.assertEqual(chunk2.stat().st_mode & 0o777, 0o600)

    def test_resume_normalizes_listed_paths(self):
        """BU-L3: `./x` / `sub//x` listed paths are normalized on
        resume so manifest, validate, archive and importer agree."""
        survivor = {
            "kind": "users", "source_id": 7,
            "reason": "duplicate_email",
            "row": {"id": 7, "email": "dup@example.com"}}
        data = json.dumps(survivor) + "\n"
        files = [
            self._chunk_entry("./quarantine.000001.jsonl",
                              "quarantine", data, [7]),
            self._chunk_entry("sub//quarantine.000002.jsonl",
                              "quarantine", data, [7]),
        ]
        out, _m = self._write_minimal_bundle(
            files, quarantine_count=2,
            quarantine_files=["./quarantine.000001.jsonl",
                              "sub//quarantine.000002.jsonl"])
        (out / "quarantine.000001.jsonl").write_text(
            data, encoding="utf-8")
        (out / "sub").mkdir()
        (out / "sub" / "quarantine.000002.jsonl").write_text(
            data, encoding="utf-8")
        old, _max_id, _rf, _ef, _qf = em._load_resume(out)
        self.assertEqual(
            [f["path"] for f in old["files"]],
            ["quarantine.000001.jsonl",
             "sub/quarantine.000002.jsonl"])
        self.assertEqual(
            old["quarantine"]["files"],
            ["quarantine.000001.jsonl",
             "sub/quarantine.000002.jsonl"])
        # The normalized manifest validates and archives under the
        # normalized names (subdirectory-listed chunk included).
        (out / "manifest.json").write_text(
            json.dumps(old, indent=2, sort_keys=True) + "\n",
            encoding="utf-8")
        ok, errors = em.validate_bundle(out)
        self.assertTrue(ok, errors)
        archive = self.tmp / "bundle.tar.gz"
        em._write_bundle_archive(out, old, archive)
        with tarfile.open(archive) as tar:
            names = tar.getnames()
        self.assertIn("quarantine.000001.jsonl", names)
        self.assertIn("sub/quarantine.000002.jsonl", names)
        self.assertFalse([n for n in names if n.startswith("./")])

    def test_merge_resume_cutoffs_keep_all_wins_either_side(self):
        """BM-L4: merged manifest cutoff is the more permissive of
        old/new; explicit keep-all (null) from either run wins."""
        m = em._merge_resume_cutoffs
        # null + numeric, both directions
        self.assertEqual(m({"stat_servers": 100},
                           {"stat_servers": None}),
                         {"stat_servers": None})
        self.assertEqual(m({"stat_servers": None},
                           {"stat_servers": 100}),
                         {"stat_servers": None})
        # numeric + numeric: older (more permissive) wins
        self.assertEqual(m({"stat_servers": 200},
                           {"stat_servers": 100}),
                         {"stat_servers": 100})
        self.assertEqual(m({"stat_servers": 100},
                           {"stat_servers": 200}),
                         {"stat_servers": 100})
        # null + null; kinds present on one side only carry over
        self.assertEqual(m({"a": None}, {"a": None, "b": 5, "c": None}),
                         {"a": None, "b": 5, "c": None})
        self.assertEqual(m({"a": 5}, {}), {"a": 5})
        # garbage old values ignored
        self.assertEqual(m({"a": 5}, {"a": "junk", "b": True}),
                         {"a": 5})

    def test_resume_keep_all_cutoff_survives_flag_change(self):
        """BM-L4 integration: resuming a keep-all bundle without the
        --*-days 0 flags must keep null cutoffs in the manifest (and
        vice versa), so the importer cannot prune kept history."""
        manifest, _b, _r, _q = self.run_ok("v1_kinds.sql")
        out = self.last_out
        self.assertTrue(all(
            v is None for v in manifest["retention_cutoffs"].values()))
        dump = self.build_dump("v1_kinds.sql")
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--dump", str(dump),
             "--out", str(out), "--resume", str(out), "--no-archive"],
            capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest, _b, _r, _q = self.load_bundle(out)
        self.assertTrue(all(
            v is None for v in manifest["retention_cutoffs"].values()),
            manifest["retention_cutoffs"])

    def test_failed_jobs_and_migrations_dropped(self):
        """Extras (b): failed_jobs / migrations are recorded in the
        manifest's dropped_tables with row counts, not silently skipped."""
        extra = """
CREATE TABLE `failed_jobs` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `payload` text,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `failed_jobs` (`id`, `payload`) VALUES (1,'x'),(2,'y');
CREATE TABLE `migrations` (
  `id` int NOT NULL AUTO_INCREMENT,
  `migration` varchar(255) NOT NULL,
  `batch` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `migrations` (`id`, `migration`, `batch`) VALUES
(1,'a',1),(2,'b',1),(3,'c',2);
"""
        manifest, _bundle, _recs, _quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra)
        dt = manifest["dropped_tables"]
        self.assertEqual(dt["failed_jobs"]["rows"], 2)
        self.assertEqual(dt["failed_jobs"]["reason"],
                         "transient queue state; never imported")
        self.assertEqual(dt["migrations"]["rows"], 3)
        self.assertEqual(dt["migrations"]["reason"],
                         "Laravel bookkeeping; no PG equivalent")

    def test_settings_duplicate_names(self):
        """Extras (6): duplicate v2_settings.name rows — winner matches
        the batch-5 DB rule (exact-lowercase, then latest updated_at,
        then id; D-M37) and the loser is counted dropped_other."""
        extra = """
INSERT INTO `v2_settings` (`id`, `group`, `type`, `name`, `value`, `created_at`, `updated_at`) VALUES
(9,'general','site','app_name','Duplicate Panel','2023-11-14 22:13:20','2023-11-14 22:13:20');
"""
        manifest, bundle, _recs, _quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra)
        self.assertEqual(bundle["settings"]["app_name"], "Duplicate Panel")
        self.assertEqual(manifest["kinds"]["settings"]["dropped_other"], 1)
        dropped = manifest["dropped_other_rows"]["settings"]
        self.assertEqual(len(dropped), 1)
        self.assertEqual(dropped[0]["id"], "app_name")
        self.assertEqual(dropped[0]["reason"], "duplicate_setting_name")

    def test_stat_users_seven_day_window(self):
        """Blocker-2 (user policy 2026-12-10): stat_users keeps only the
        most recent 7 days of the dump, anchored at the latest record_at;
        retained rows are then AGGREGATED (option (a)) so the bundle
        has one row per unique-key group."""
        t = 1779379200  # 2026-05-21 (the real dump's max record_at)
        extra = f"""
CREATE TABLE `v2_stat_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `server_rate` decimal(10,2) NOT NULL,
  `u` bigint NOT NULL,
  `d` bigint NOT NULL,
  `record_type` char(2) NOT NULL,
  `record_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_stat_user` (`id`, `user_id`, `server_rate`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(1,10,1.00,100,200,'d',{t},{t},{t}),
(2,10,1.00,100,200,'d',{t - 6 * 86400},{t},{t}),
(3,10,1.00,100,200,'d',{t - 7 * 86400},{t},{t}),
(4,10,1.00,100,200,'d',{t - 7 * 86400 - 1},{t},{t}),
(5,10,2.00,100,200,'d',{t - 60 * 86400},{t},{t}),
(6,10,1.00,100,200,'d',{t},{t},{t});
"""
        # Defaults: stat_users cutoff = max record_at - 7d.
        manifest, _bundle, recs, _quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra, retention_all=False)
        # Rows 1 and 6 share a group (user 10, rate 1.00, 'd', t):
        # folded into one row (min id 1, u/d summed exactly).
        self.assertEqual({r["id"] for r in recs["stat_users"]},
                         {1, 2, 3})
        merged_row = [r for r in recs["stat_users"] if r["id"] == 1][0]
        self.assertEqual((merged_row["u"], merged_row["d"]), (200, 400))
        self.assertEqual(
            manifest["kinds"]["stat_users"]["dropped_retention"], 2)
        self.assertEqual(manifest["retention_cutoffs"]["stat_users"],
                         t - 7 * 86400)
        self.assertEqual(manifest["retention"]["stat_users_days"], 7)
        agg = manifest["kinds"]["stat_users"]["aggregation"]
        self.assertEqual(
            {k: agg[k] for k in
             ("input_rows", "output_rows", "merged", "groups",
              "input_u", "input_d", "output_u", "output_d",
              "max_group_rows")},
            {"input_rows": 4, "output_rows": 3, "merged": 1, "groups": 3,
             "input_u": 400, "input_d": 800, "output_u": 400,
             "output_d": 800, "max_group_rows": 2})
        self.assertEqual(
            manifest["kinds"]["stat_users"]["merged"], 1)
        report = json.loads((self.last_out / "report.json").read_text())
        review = [r for r in report["review"]
                  if r["code"] == "stat_users_aggregated"]
        self.assertEqual(len(review), 1)
        self.assertEqual(review[0]["count"], 3)
        self.assertEqual(
            [r for r in report["review"]
             if r["code"] == "stat_users_duplicate_groups"], [])
        # --stat-days 0 keeps everything (keep-all). Row 4's record_at
        # is 1s before row 3's, so it is its own group.
        manifest2, _b2, recs2, _q2 = self.run_ok(
            "v1_kinds.sql", extra_sql=extra,
            extra_args=["--stat-days", "0"], retention_all=False)
        self.assertEqual({r["id"] for r in recs2["stat_users"]},
                         {1, 2, 3, 4, 5})
        self.assertIsNone(
            manifest2["retention_cutoffs"]["stat_users"])
        agg2 = manifest2["kinds"]["stat_users"]["aggregation"]
        self.assertEqual(
            {k: agg2[k] for k in
             ("input_rows", "output_rows", "merged", "groups")},
            {"input_rows": 6, "output_rows": 5, "merged": 1, "groups": 5})

    def test_stat_users_aggregation_exact(self):
        """Blocker-2 (user decision 2026-12-10, option (a)): aggregation
        sums u/d exactly, keeps the group's minimum id, takes
        created_at min / updated_at max, and splits on record_type and
        server_rate."""
        t = 1779379200
        extra = f"""
CREATE TABLE `v2_stat_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `server_rate` decimal(10,2) NOT NULL,
  `u` bigint NOT NULL,
  `d` bigint NOT NULL,
  `record_type` char(2) NOT NULL,
  `record_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_stat_user` (`id`, `user_id`, `server_rate`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(7,10,1.00,111,222,'d',{t},{t - 100},{t - 50}),
(8,10,1.00,333,444,'d',{t},{t - 200},{t - 10}),
(9,10,1.00,5,6,'m',{t},{t},{t}),
(10,10,2.00,7,8,'d',{t},{t},{t});
"""
        manifest, _bundle, recs, _quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra, retention_all=False)
        by_id = {r["id"]: r for r in recs["stat_users"]}
        self.assertEqual(set(by_id), {7, 9, 10})
        # Group (10, 1.00, 'd', t): rows 7+8, min id 7, exact sums,
        # created_at min, updated_at max.
        self.assertEqual(
            (by_id[7]["u"], by_id[7]["d"]), (444, 666))
        self.assertEqual(by_id[7]["created_at"], t - 200)
        self.assertEqual(by_id[7]["updated_at"], t - 10)
        self.assertEqual(by_id[7]["server_rate_bps"], 10000)
        # A different record_type / rate splits into its own group.
        self.assertEqual((by_id[9]["u"], by_id[9]["d"]), (5, 6))
        self.assertEqual(by_id[10]["server_rate_bps"], 20000)
        agg = manifest["kinds"]["stat_users"]["aggregation"]
        self.assertEqual(
            {k: agg[k] for k in
             ("input_rows", "output_rows", "merged", "groups",
              "input_u", "input_d", "output_u", "output_d",
              "max_group_rows")},
            {"input_rows": 4, "output_rows": 3, "merged": 1, "groups": 3,
             "input_u": 456, "input_d": 680, "output_u": 456,
             "output_d": 680, "max_group_rows": 2})
        # Tallies reconcile with the new merged term.
        k = manifest["kinds"]["stat_users"]
        self.assertEqual(
            k["source"],
            k["exported"] + k["quarantined"] + k["dropped_retention"]
            + k["dropped_other"] + k["malformed"] + k["resumed"]
            + k["merged"])

    def test_stat_users_record_type_case_folds_and_junk_quarantined(self):
        """P-L1: 'D' + 'd' rows with the same key fold into one group
        (the importer lowercases on import, so an un-folded 'D' would
        collide on uq_v2_stat_user_rate_record and abort the import);
        a junk record_type is quarantined instead of exported verbatim."""
        t = 1779379200
        extra = f"""
CREATE TABLE `v2_stat_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `server_rate` decimal(10,2) NOT NULL,
  `u` bigint NOT NULL,
  `d` bigint NOT NULL,
  `record_type` char(2) NOT NULL,
  `record_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_stat_user` (`id`, `user_id`, `server_rate`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(1,10,1.00,100,200,'d',{t},{t},{t}),
(2,10,1.00,300,400,'D',{t},{t},{t}),
(3,10,1.00,5,6,'x',{t},{t},{t});
"""
        manifest, _bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra, retention_all=False)
        by_id = {r["id"]: r for r in recs["stat_users"]}
        # Rows 1 ('d') + 2 ('D') fold into one group with exact sums.
        self.assertEqual(set(by_id), {1})
        self.assertEqual((by_id[1]["u"], by_id[1]["d"]), (400, 600))
        self.assertEqual(by_id[1]["record_type"], "d")
        # Row 3 ('x') is quarantined, not exported.
        q = {(x["kind"], x["source_id"]): x["reason"] for x in quar}
        self.assertEqual(q[("stat_users", 3)], "unknown_record_type")
        agg = manifest["kinds"]["stat_users"]["aggregation"]
        self.assertEqual(agg["input_rows"], 2)
        self.assertEqual(agg["merged"], 1)

    def test_stat_servers_record_type_case_folds_and_junk_quarantined(self):
        """V-L2: same contract as stat_users — 'D' folds to 'd' and a
        junk record_type is quarantined instead of exported verbatim.
        (The old exporter only warned and passed the value through, but
        the importer rejects anything outside d/m and aborts the whole
        import transactionally.) NOTE: stat_servers retention is
        export-anchored (2 calendar months), so the fixture rows use a
        recent record_at; the fixed 2026-05-21 epoch the stat_users
        test uses would be dropped by retention first."""
        t = int(time.time()) - 86400
        extra = f"""
CREATE TABLE `v2_stat_server` (
  `id` int NOT NULL AUTO_INCREMENT,
  `server_id` int NOT NULL,
  `server_type` char(11) NOT NULL,
  `u` bigint NOT NULL,
  `d` bigint NOT NULL,
  `record_type` char(1) NOT NULL,
  `record_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_stat_server` (`id`, `server_id`, `server_type`, `u`, `d`, `record_type`, `record_at`, `created_at`, `updated_at`) VALUES
(1,1,'vless',100,200,'d',{t},{t},{t}),
(2,1,'vless',300,400,'D',{t},{t},{t}),
(3,1,'vless',5,6,'x',{t},{t},{t});
"""
        _manifest, _bundle, recs, quar = self.run_ok(
            "v1_kinds.sql", extra_sql=extra, retention_all=False)
        by_id = {r["id"]: r for r in recs["stat_servers"]}
        # Rows 1 ('d') + 2 ('D' folded to 'd') both export; they
        # share the target unique key, and the IMPORTER folds them
        # into one summed row (R3 P1-9 aggregate_stat_servers) —
        # exporting both is the contract, aborting was the bug.
        self.assertEqual(set(by_id), {1, 2})
        self.assertEqual(by_id[2]["record_type"], "d")
        # Row 3 ('x') is quarantined, not exported.
        q = {(x["kind"], x["source_id"]): x["reason"] for x in quar}
        self.assertEqual(q[("stat_servers", 3)], "unknown_record_type")

    def test_override_admin_password_hash(self):
        """Admin override: --override-admin-password-hash applies a
        pre-computed bcrypt hash verbatim (no plaintext re-entry), and
        combining it with a plaintext password is refused."""
        import bcrypt
        pw_hash = bcrypt.hashpw(b"SomePass123",
                                bcrypt.gensalt(rounds=10)).decode("ascii")
        dump = """
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(255) NOT NULL,
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `is_admin`, `created_at`, `updated_at`) VALUES
(5,'old-admin@example.com','5d41402abc4b2a76b9719d911017c592',1,1700000000,1700000000);
"""
        manifest, _bundle, recs, _quar = self.run_raw_ok(
            dump,
            extra_args=["--override-admin-email", "admin@example.com",
                        "--override-admin-password-hash", pw_hash])
        admin = [r for r in recs["users"] if r["id"] == 5][0]
        self.assertEqual(admin["email"], "admin@example.com")
        self.assertEqual(admin["password"], pw_hash)
        self.assertIsNone(admin.get("password_algo"))
        self.assertIsNone(admin.get("password_salt"))
        self.assertTrue(bcrypt.checkpw(b"SomePass123",
                                       admin["password"].encode("ascii")))
        self.assertTrue(
            manifest["admin_override"]["password_changed"])
        # Combining hash + plaintext is refused.
        proc, _out = self.run_export(
            self.write_dump(dump), "bundle2",
            ["--override-admin-email", "admin@example.com",
             "--override-admin-password-hash", pw_hash,
             "--override-admin-password", "SomePass123"])
        self.assertEqual(proc.returncode, 2)
        # A malformed hash is refused.
        proc, _out = self.run_export(
            self.write_dump(dump), "bundle3",
            ["--override-admin-email", "admin@example.com",
             "--override-admin-password-hash", "not-a-bcrypt-hash"])
        self.assertEqual(proc.returncode, 2)

    def test_keepall_retention_cutoffs_explicit_nulls(self):
        """Extras (c/B11): a keep-all manifest carries explicit nulls in
        retention_cutoffs, so the verifier obeys keep-all instead of
        deriving cutoffs from exported_at."""
        manifest, _bundle, _recs, _quar = self.run_ok("v1_kinds.sql")
        cutoffs = manifest["retention_cutoffs"]
        self.assertEqual(set(cutoffs), {
            "stat_users", "stat_servers", "admin_audit_logs",
            "machine_load_history", "mail_logs"})
        self.assertTrue(all(v is None for v in cutoffs.values()))
        import verify
        self.assertEqual(verify.Verifier()._retention_cutoffs(manifest),
                         {})

    def test_tarball_bare_names_and_sha256_sidecar(self):
        """Extras (7): the tarball has bare filenames (no directory
        prefix) and a .sha256 sidecar in sha256sum -c format."""
        dump_path = self.build_dump("v1_kinds.sql")
        out = self.tmp / "bundle"
        cmd = [sys.executable, str(SCRIPT), "--dump", str(dump_path),
               "--out", str(out)] + RETENTION_ALL
        proc = subprocess.run(cmd, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        tarball = out.with_suffix(".tar.gz")
        sidecar = Path(str(tarball) + ".sha256")
        self.assertTrue(tarball.is_file())
        self.assertTrue(sidecar.is_file())
        with tarfile.open(tarball, "r:gz") as tf:
            names = tf.getnames()
        self.assertIn("manifest.json", names)
        self.assertTrue(all("/" not in n for n in names))
        digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
        self.assertEqual(
            sidecar.read_text(encoding="utf-8"),
            f"{digest}  {tarball.name}\n")
        # The sidecar verifies with sha256sum -c from the bundle dir.
        chk = subprocess.run(
            ["sha256sum", "-c", sidecar.name],
            cwd=tarball.parent, capture_output=True, text=True)
        self.assertEqual(chk.returncode, 0, chk.stderr)

    def test_admin_override(self):
        """Admin override (user requirement 2026-12-10): the primary
        admin (lowest id with is_admin=1) gets the new email and a
        bcrypt cost-10 password hash; other admins are untouched.
        The test password below is a synthetic fixture value, not a
        real credential."""
        try:
            import bcrypt
        except ImportError:
            self.skipTest("bcrypt not installed")
        test_pw = "TestAdminPass123!"
        manifest, _bundle, recs, _quar = self.run_raw_ok(
            self.ADMIN_OVERRIDE_DUMP,
            extra_args=["--override-admin-email", "admin@example.com",
                        "--override-admin-password", test_pw])
        users = {u["id"]: u for u in recs["users"]}
        admin = users[5]
        self.assertEqual(admin["email"], "admin@example.com")
        self.assertTrue(admin["password"].startswith("$2b$10$"))
        self.assertEqual(len(admin["password"]), 60)
        self.assertTrue(bcrypt.checkpw(
            test_pw.encode(), admin["password"].encode()))
        self.assertIsNone(admin["password_algo"])
        self.assertIsNone(admin["password_salt"])
        self.assertEqual(users[9]["email"],
                         "second-admin@example.com")  # untouched
        self.assertEqual(users[10]["email"], "user@example.com")
        ao = manifest["admin_override"]
        self.assertEqual(ao["user_id"], 5)
        self.assertEqual(ao["old_email"], "old-admin@example.com")
        self.assertEqual(ao["new_email"], "admin@example.com")
        self.assertTrue(ao["password_changed"])
        self.assertEqual(ao["password_cost"], 10)
        self.assertEqual(ao["other_admin_emails"],
                         ["second-admin@example.com"])

    def test_without_admin_override_matches_declared_null_type(self):
        manifest, _bundle, recs, _quar = self.run_raw_ok(
            self.ADMIN_OVERRIDE_DUMP)
        self.assertIsNone(manifest["admin_override"])
        self.assertEqual({user["id"]: user["email"] for user in recs["users"]},
                         {5: "old-admin@example.com",
                          9: "second-admin@example.com",
                          10: "user@example.com"})
        schema = json.loads((HERE.parent / "manifest.schema.json").read_text(
            encoding="utf-8"))["properties"]["admin_override"]
        declared = schema["type"]
        if isinstance(declared, str):
            declared = [declared]
        self.assertIn("null", declared)

    def test_admin_email_only_override_matches_declared_value_types(self):
        manifest, _bundle, recs, _quar = self.run_raw_ok(
            self.ADMIN_OVERRIDE_DUMP,
            extra_args=["--override-admin-email", "admin@example.com"])
        users = {user["id"]: user for user in recs["users"]}
        self.assertEqual(users[5]["email"], "admin@example.com")
        self.assertEqual(users[5]["password"], "5d41402abc4b2a76b9719d911017c592")
        self.assertEqual(users[9]["email"], "second-admin@example.com")
        self.assertEqual(users[10]["email"], "user@example.com")
        override = manifest["admin_override"]
        self.assertIs(override["password_changed"], False)
        self.assertIsNone(override["password_cost"])
        manifest_schema = json.loads(
            (HERE.parent / "manifest.schema.json").read_text(encoding="utf-8"))
        with self.subTest(field="bundle_json_sha256"):
            digest_schema = manifest_schema["properties"]["bundle_json_sha256"]
            self.assertIn("bundle_json_sha256", manifest_schema["required"])
            self.assertEqual(digest_schema["type"], "string")
            self.assertRegex(manifest["bundle_json_sha256"],
                             digest_schema["pattern"])
        schema = manifest_schema["properties"]["admin_override"]
        self.assertTrue(set(schema["required"]).issubset(override))
        # Compare these emitted value types using the standard library.
        # This assertion does not implement complete JSON Schema validation.
        value_types = {str: "string", int: "integer", bool: "boolean",
                       list: "array", type(None): "null"}
        for name, value in override.items():
            with self.subTest(field=name):
                declared = schema["properties"][name]["type"]
                if isinstance(declared, str):
                    declared = [declared]
                self.assertIn(value_types[type(value)], declared)

    def test_admin_override_email_collision(self):
        """The override aborts (exit 2) when the new admin email is
        already used by a different user — importing a duplicate email
        would abort the whole import on the UNIQUE constraint."""
        dump = self.ADMIN_OVERRIDE_DUMP.replace(
            "'user@example.com'", "'admin@example.com'")
        dump_path = self.write_dump(dump)
        proc, _out = self.run_export(dump_path, extra_args=[
            "--override-admin-email", "admin@example.com",
            "--override-admin-password", "TestAdminPass123!"])
        self.assertEqual(proc.returncode, 2)
        self.assertIn("already used by user id 10", proc.stderr)


class TestRound2R4(ExportCase):
    """Round-2 R4: quarantine cascade, dump parser forms, negative
    money, dedup winner, output safety."""

    def test_quarantined_parent_cascades_to_children(self):
        # User 14 is quarantined (duplicate email). Their ticket and
        # its message must quarantine too, not export and abort the
        # import on FK (D-H4), with either parents or children first in
        # the dump.
        extra = """
CREATE TABLE `v2_ticket` (
  `id` int NOT NULL, `user_id` int NOT NULL, `subject` varchar(255) NOT NULL,
  `level` int NOT NULL DEFAULT '0', `status` int NOT NULL DEFAULT '0',
  `reply_status` int NOT NULL DEFAULT '1', `last_reply_user_id` int DEFAULT NULL,
  `created_at` int NOT NULL, `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)) ENGINE=InnoDB;
INSERT INTO `v2_ticket` (`id`, `user_id`, `subject`, `level`, `status`, `reply_status`, `last_reply_user_id`, `created_at`, `updated_at`) VALUES
(90,14,'dup user ticket',0,0,0,NULL,1700000000,1700000000);
CREATE TABLE `v2_ticket_message` (
  `id` int NOT NULL, `user_id` int NOT NULL, `ticket_id` int NOT NULL,
  `message` text NOT NULL, `created_at` int NOT NULL,
  `updated_at` int NOT NULL, PRIMARY KEY (`id`)) ENGINE=InnoDB;
INSERT INTO `v2_ticket_message` (`id`, `user_id`, `ticket_id`, `message`, `created_at`, `updated_at`) VALUES
(90,10,90,'reply on dup ticket',1700000000,1700000000);
"""
        base = (FIXTURES / "v1_kinds.sql").read_text(encoding="utf-8")
        for order, sql in (("parents_first", base + "\n" + extra),
                           ("children_first", extra + "\n" + base)):
            with self.subTest(order=order):
                _manifest, _bundle, recs, quar = self.run_raw_ok(
                    sql, out_name=f"cascade-{order}")
                self.assertNotIn(90, {t["id"] for t in recs.get("tickets", [])})
                self.assertNotIn(
                    90, {m["id"] for m in recs.get("ticket_messages", [])})
                reasons = {(q["kind"], q["source_id"]): q["reason"] for q in quar}
                self.assertEqual(reasons[("tickets", 90)], "dangling_user_id")
                self.assertEqual(
                    reasons[("ticket_messages", 90)], "dangling_ticket_id")

    def test_parser_mysql_forms(self):
        # Doubled-quote escape, introducers, schema-qualified INSERT,
        # unquoted CREATE columns, ON DUPLICATE KEY UPDATE (D-M31).
        dump = self.write_dump("""
USE panel;
CREATE TABLE panel.v2_notice (
  id int NOT NULL, sort int, title varchar(255), content text,
  show tinyint, img_url varchar(512), tags text,
  created_at int, updated_at int, PRIMARY KEY (id));
INSERT INTO `panel`.`v2_notice` (`id`, `sort`, `title`, `content`, `show`, `img_url`, `tags`, `created_at`, `updated_at`) VALUES
(1,0,'it''s fine',_utf8mb4'body',1,NULL,'[]',1700000000,1700000000),
(2,0,N'national','x',1,NULL,'[]',1700000000,1700000000)
ON DUPLICATE KEY UPDATE title=VALUES(title);
""")
        proc, out = self.run_export(dump, "bundle")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        _m, bundle, _r, _q = self.load_bundle(out)
        titles = {n["id"]: n["title"] for n in bundle["notices"]}
        self.assertEqual(titles, {1: "it's fine", 2: "national"})

    def test_negative_balance_quarantines(self):
        extra = """
INSERT INTO `v2_user` (`id`, `email`, `password`, `balance`, `created_at`, `updated_at`) VALUES
(50,'neg@example.com','hash',-100,1700000000,1700000000);
"""
        _m, _b, recs, quar = self.run_ok("v1_kinds.sql", extra_sql=extra)
        self.assertNotIn(50, {u.get("id") for u in recs.get("users", [])})
        reasons = {(q["kind"], q["source_id"]): q["reason"] for q in quar}
        self.assertEqual(reasons[("users", 50)], "negative_balance")

    def test_dedup_lowest_id_wins_out_of_order(self):
        # Dump order 60 then 59 with the same email: 59 must win
        # (importer processes in id order; D-M32).
        extra = """
INSERT INTO `v2_user` (`id`, `email`, `password`, `created_at`, `updated_at`) VALUES
(60,'same@example.com','hash',1700000000,1700000000),
(59,'SAME@example.com','hash',1700000000,1700000000);
"""
        _m, _b, recs, quar = self.run_ok("v1_kinds.sql", extra_sql=extra)
        ids = {u.get("id") for u in recs.get("users", [])}
        self.assertIn(59, ids)
        self.assertNotIn(60, ids)

    def test_negative_days_rejected(self):
        dump = self.build_dump("v1_kinds.sql")
        proc, _out = self.run_export(
            dump, "bundle", extra_args=["--stat-days", "-1"],
            retention_all=False)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("--stat-days must be >= 0", proc.stderr)

    def test_validate_bundle_non_dict_manifest(self):
        bundle = self.tmp / "bad"
        bundle.mkdir()
        (bundle / "manifest.json").write_text("[1,2]")
        ok, errors = em.validate_bundle(bundle)
        self.assertFalse(ok)
        self.assertTrue(any("not a JSON object" in e for e in errors))



class TestAuditSanitizeRound4T3(unittest.TestCase):
    """D4-M1/M2/L10: exporter scrubs audit payload + uri."""

    def test_payload_five_shapes(self):
        raw = {
            "key_content": "-----BEGIN PRIVATE KEY-----\nx",
            "password": "pw",
            "foo_psk": "psk",
            "Key_Content": "pem-ish",
            "auth_token": "tok",
            "items": [
                "-----BEGIN PRIVATE KEY-----\nx",
                "keep",
                ["-----BEGIN EC PRIVATE KEY-----\nx", 7],
            ],
            "name": "node-1",
            "protocol_settings": {"encryption": {
                "enabled": True,
                "encryption": "client-public",
                "decryption": "server-private"}},
        }
        self.assertEqual(
            em.sanitize_audit_payload(raw),
            {"items": ["keep", [7]], "name": "node-1",
             "protocol_settings": {"encryption": {
                 "enabled": True, "encryption": "client-public"}}})

    def test_uri(self):
        self.assertEqual(
            em.sanitize_audit_uri(
                "/api/v2/real-secure/server/manage/save?token=abc#x"),
            "/api/v2/{secure_path}/server/manage/save")
        self.assertEqual(
            em.sanitize_audit_uri("/api/v1/real-secure/user/fetch"),
            "/api/v1/{secure_path}/user/fetch")
        self.assertEqual(
            em.sanitize_audit_uri("/server/manage/sort"),
            "/server/manage/sort")


if __name__ == "__main__":
    unittest.main()
