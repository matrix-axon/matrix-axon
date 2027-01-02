# Changelog

Notable changes to each release, newest first.
The same notes are on the [GitHub Releases](https://github.com/matrix-axon/matrix-axon/releases) page.

## v0.4.4 - 2027-01-02

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): create, edit and enable image packs (ADR 0156) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1779
* feat(web): hide image pack rooms (ADR 0156) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1780
#### Bug Fixes
* fix(sync): keep an unread count while its read position is not loaded by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1747
* fix(web): stop a covered thread reply from holding the room receipt back by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1765
#### Other Changes
* Keep messages unread while Axon is unfocused or idle by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1770


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.4.3...v0.4.4

## v0.4.3 - 2027-01-01

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* feat(server): report room-key backup coverage before a recovery reset (#1636) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1736
* feat(web): check room-key backups before an encryption recovery reset (#1636) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1737
* fix(web): update js-yaml to 4.3.3 to resolve GHSA-2xrw-5p2q-h55j by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1744
* fix(server): say when no browser approval arrived for a recovery reset by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1738
* fix(web): name the account to approve a recovery reset as by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1739
* fix(client): update zbus to 5.19.3 for RUSTSEC-2026-0752 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1769
#### Features
* feat(server): send polls, votes and poll ends (ADR 0155 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1731
* feat(web): show polls and vote in them (ADR 0155 step 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1734
* feat(web): Offer an encryption choice when starting DMs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1727
* feat(tui): show, vote in, create and end polls (ADR 0155 step 5) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1746
* feat(web): create and end polls, and one composer menu (ADR 0155 step 4) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1745
* feat(server): read enabled image packs and announce pack changes (ADR 0156) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1763
* feat(web): show the activity dot on a room whose only unread is a thread by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1767
#### Bug Fixes
* fix(web): catch up threads after a reconnect, and never flag my own reply by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1733
#### Documentation
* docs(adr): propose image pack management (ADR 0156) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1748
#### Build and CI
* ci: keep macOS release builds from losing the runner race by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1735


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.4.2...v0.4.3

## v0.4.2 - 2026-12-30

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* chore(client): update zbus to 5.19.2 and drop the RUSTSEC-2026-0724 ignore by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1714
* update minimatch pin to resolve CVE-2026-162207 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1730
#### Features
* feat(server): read and count Matrix polls (ADR 0155 step 1) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1713
* feat(server): say on live frames whether an event notifies by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1717
#### Bug Fixes
* fix(web): allow sign-out and server changes when Axon is offline by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1703
* fix(sync): stop holding and clearing unread counts of rooms with unread messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1712
* fix(sync): fetch late federated events that arrive inside a limited-sync hole by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1704
* fix(web): contain search results and show message context by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1715
* fix(web): post only notifications that match a push rule by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1718


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.4.1...v0.4.2

## v0.4.1 - 2026-12-28

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* chore(client): ignore RUSTSEC-2026-0724 until Tauri plugins take zbus 6 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1689
#### Features
* feat(web): add Mark read to the room menu by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1677
* feat(web): say when a homeserver has ended an account's session by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1679
* feat(tui): say when a homeserver has ended an account's session by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1680
* feat(server): confirm tracked message delivery across restarts by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1687
#### Bug Fixes
* fix(web): wait for a timed-out send's event before calling it failed by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1675
* fix(sync): record a leave for a room the SDK does not know by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1676
* fix(sync): sign an account out when its homeserver ends the session by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1678
* fix(sync): recover live timeline writes through durable gap repair by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1681
* fix(deploy): check Postgres readiness over TCP, not the Unix socket by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1686
* fix(web): include unread threads in "Mark all as read" by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1695
* fix(web): recover unsent messages after a restart by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1688
#### Documentation
* docs(adr): propose poll support (ADR 0155) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1693
#### Dependencies
* fix(shell): update field-offset past yanked 0.3.6 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1694


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.4.0...v0.4.1

## v0.4.0 - 2026-12-26

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Breaking Changes
* feat(server)!: accept an incoming verification only when a client asks by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1659
#### Features
* feat(server): mark many rooms read in one request by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1657
* feat(web): mark the shown unread rooms as read by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1658
* feat(web): ask before accepting an incoming verification by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1660
#### Bug Fixes
* fix(sync): send verification replies in a room without waiting by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1663
* fix(web): keep Matrix IDs in one piece on verification cards by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1664
#### Build and CI
* ci: fix a race in the embedded web client smoke test by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1662


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.16...v0.4.0

## v0.3.16 - 2026-12-25

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix(sync): never join a DM invite to look for a verification request by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1623
#### Features
* feat(web): set up and reset Matrix encryption recovery by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1622
* feat(web): add Leave room to the room menu, and fix /leave for the last member by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1641
* feat(web): verify another user from User information by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1648
* feat(gateway): authorize devices with durable, revocable bindings by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1646
#### Bug Fixes
* fix(sync): ignore verification requests addressed to someone else by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1631
* fix(web): name the device and the account in verifications by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1632
* fix(web): add Back to User Information opened from the member list by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1638
* fix(server): stop counting reactions, poll votes and redactions as unread by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1640


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.15...v0.3.16

## v0.3.15 - 2026-12-24

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): set up and reset account encryption recovery by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1599
* feat(web): add a setting to sort favorites by recent activity by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1613
#### Bug Fixes
* fix(sync): place backfilled events before newer ones in arrival order by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1614
* fix(web): close the open pop-up with Android's Back button by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1615
* fix(sync): stop SAS verifications from being cancelled or left without an outcome by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1616


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.14...v0.3.15

## v0.3.14 - 2026-12-23

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix(web): update parse5 and domutils to resolve dependency advisories by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1592
#### Features
* feat(web): room menu on the room list, by right-click or long press by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1587
* feat(server): let an account turn off all notifications by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1595
* feat(web): set account notification settings in Settings by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1596
#### Bug Fixes
* fix(web): drop a dragged favorite on Android, where the drop loses its key by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1591
* fix(web): keep a cleared unread badge when an older room list lands by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1602
#### Documentation
* docs: design upload progress and stall bounds for media staging (ADR 0150) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1566
#### Dependencies
* build(deps): update Matrix SDK to 0.21.0 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1588


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.13...v0.3.14

## v0.3.13 - 2026-12-20

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): settle asynchronous media sends at logout by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1552
* feat(web): notification glyph, mark a room as a DM, shorter Room Information details by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1561
* feat(web): show sender-mismatch warnings and encryption details by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1567
* feat(web): edit Matrix account profiles by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1570
* feat(tui): paginate and search /whereami members by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1571
#### Documentation
* docs(adr): propose a hosted mobile push gateway by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1568
#### Build and CI
* ci: gate rustdoc warnings in the pre-push hooks and CI by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1559
* fix(ci): wait for a downloaded iOS simulator before the launch check installs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1572


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.12...v0.3.13

## v0.3.12 - 2026-12-19

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): automatic homeserver link previews in the browser by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1530
#### Bug Fixes
* fix(api): place imported history after bridge portal setup by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1534
* fix(web): display imported messages after portal setup by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1535
* fix(tui): keep imported messages below bridge portal setup by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1536
#### Build and CI
* ci(android): check that Firebase accepts the signing certificate by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1549


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.11...v0.3.12

## v0.3.11 - 2026-12-18

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): reconcile unknown asynchronous media sends from sync by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1528
* feat(server): notification modes on the room list, and a direct-message route by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1529
* feat(server): preserve sender mismatch warnings on linked events by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1527
#### Bug Fixes
* fix(web): give the audio preview a width that does not depend on its wrapper by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1525
#### Dependencies
* build(deps): update the desktop shell to Tauri 2.13 and its gtk-rs 0.19 stack by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1506
#### Build and CI
* ci(ios): make the iOS sharing job cheaper and less flaky by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1531


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.10...v0.3.11

## v0.3.10 - 2026-12-17

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix(deps): update matrix-sdk to 0.20.1 with its security fixes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1516
#### Features
* feat(web): room notification modes and low-priority rooms by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1519
* feat(server): asynchronous send-media admission, worker and routes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1517


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.9...v0.3.10

## v0.3.9 - 2026-12-17

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* pin semver to ^7.8.6 to clear GHSA-rfgr-cjwv-66j6 regexp DOS vulnerability and vite bump to avoid CVE by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1499
#### Features
* feat(server): durable records and a dispatch boundary for asynchronous media sends by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1501
* feat(web): quote selected composer lines with a shortcut by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1504
#### Bug Fixes
* fix(web): open room member information before starting a DM by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1502
#### Build and CI
* ci: check that Tauri crates and their JS packages agree on major.minor by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1508
#### Other Changes
* fix(store): count lock waiters from pg_locks in the bridge fence test by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1500
* test(sync): assert a setup request finished, not that none is in flight by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1503


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.8...v0.3.9

## v0.3.8 - 2026-12-15

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix: guard SDK Megolm decryptions against shared replay history by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1486
#### Features
* feat(server): stall-bound staging uploads and cap staged bytes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1487
* feat(web): paginate Room Information members and show power levels by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1488
#### Bug Fixes
* fix(web): keep a bridged room's messages when scroll-back crosses hidden history by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1492
#### Build and CI
* fix(packaging): declare the glibc 2.35 floor on the deb and rpm packages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1490


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.7...v0.3.8

## v0.3.7 - 2026-12-15

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): stream a media send's original to the homeserver by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1465
#### Bug Fixes
* fix(web): show DM peer avatars for named DMs, fetched per visible row and cached by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1477
* fix(web): ship the third-party license list in the Docker image by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1478
* fix(web): make check:api run on Windows by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1480
#### Dependencies
* build(web): upgrade to pnpm 12.29.0 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1479


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.6...v0.3.7

## v0.3.6 - 2026-12-14

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): add a setting to skip notifications while Axon is on screen by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1451
* feat(server): configure the expected bridge per account and room by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1453
* feat(tui): publish Debian and RPM packages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1452
* feat(web): grow the composer with its draft on wide screens by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1466
* feat(tui): browse a space's rooms with /space, and preview and join unjoined ones by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1455
* feat(api): paginate projected room members and resolve their power levels by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1470
#### Bug Fixes
* fix(web): send large shell uploads in chunks so Android no longer crashes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1450
* fix(web): refresh mobile timelines on resume and recover notification taps by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1471
* fix(server): ship third-party notices in the packages and Docker image by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1472


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.5...v0.3.6

## v0.3.5 - 2026-12-11

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): give each Settings page its own route (ADR 0148 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1437
#### Bug Fixes
* fix(core): keep a link's own closing parenthesis in body_urls by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1439
* fix(web): keep a link's closing parenthesis and preview a keyboard-pasted link by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1440
#### Performance
* fix(tui): cache /whereami member rows instead of re-wrapping them every frame by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1445
#### Documentation
* docs(install): install Debian and Ubuntu packages from apt.matrixaxon.org by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1442
* docs: design chunked request bodies for the shell transport by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1443
#### Other Changes
* fix(web): pill a mention followed by a colon by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1438


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.4...v0.3.5

## v0.3.4 - 2026-12-10

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* update css-what to resolve CVE-2026-141400 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1427
#### Bug Fixes
* fix(web): keep the newest message in view while the phone composer grows by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1430
* fix(web): render user pills with the member's display name by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1431


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.3...v0.3.4

## v0.3.3 - 2026-12-10

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* update serde by minor version since package was yanked by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1412
#### Bug Fixes
* fix(server): stop sending to an APNs environment the key is not valid for by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1409
* fix(sync): load existing pins for Room Information by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1413
* fix(web): make the room filter easier to use on touch devices by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1414
#### Documentation
* docs: define patch-free MSC4153 bridge support by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1410
* docs(adr): 0148 split web Settings into four pages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1411
* docs(install): explain F-Droid "Signature mismatch, can't install" by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1415


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.2...v0.3.3

## v0.3.2 - 2026-12-08

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* chore(dependencies): update serde_json to eliminate RUSTSEC-2026-0649 and -0650 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1395
#### Features
* feat(web): add per-account insecure device exclusion and send recovery by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1385
* feat(server): report withheld room keys on outgoing events by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1398
* feat(web): show when Axon withholds an outgoing room key by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1399
#### Documentation
* docs(winget): match the publisher to the registry, add the VCRedist dependency, and document installing with winget by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1393
#### Dependencies
* chore(deps): vendor matrix-sdk with a prepare step and a transmit guard for the async-send dispatch boundary by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1378
#### Build and CI
* ci(web): run the iPhone e2e lane on pull requests and report a red main by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1381
* ci(winget): open winget-pkgs pull requests from the release workflow by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1394


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.1...v0.3.2

## v0.3.1 - 2026-12-07

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): read and set room notification modes and account defaults by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1371
* feat: retry trust-refused Matrix messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1372
#### Bug Fixes
* fix: preserve line breaks in formatted web messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1370
* fix(sync): keep syncing after declining an invite (backport an upstream SDK fix) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1388


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.3.0...v0.3.1

## v0.3.0 - 2026-12-05

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Breaking Changes
* build(deps)!: update matrix-sdk to 0.20.0 and ruma to 0.18 (sign-in needs MAS ≥ 1.0.0, Synapse ≥ 1.138.0) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1355
#### Security
* update dompurify to address GHSA-qm7q-q8h9-jg8q and CVE-2026-144292  by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1352
#### Features
* feat(web): relocate the web client at run time (ADR 0144 step 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1339
* feat(deploy): serve Axon under a path: container, compose, proxies and docs (ADR 0144 step 4) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1354
* feat(tui): send video and audio kinds and use the advertised upload limit by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1361
#### Bug Fixes
* fix(media): serve room and member avatars from current joined state by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1359
#### Build and CI
* ci(android): build, sign and attach the release APK on v* tags by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1351


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.2.4...v0.3.0

## v0.2.4 - 2026-12-03

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* chore(web): update minimatch to resolve CVE 2026-140006 and 2026-140008 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1325
* bump pin-project-lite because prior version was yanked by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1338
#### Features
* feat(server): serve under a configurable base_path (ADR 0144 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1334
* feat(web): send-time thumbnails for PDFs and images the server cannot decode by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1342
* feat(web): browse nested Matrix spaces by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1343
#### Bug Fixes
* fix(web): cap timeline images at thumbnail size by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1328
* fix(web): ignore the saved composer height on narrow screens by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1335
* fix(web): make a composer preview card that is not ready look unfinished by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1340
* fix(server): expose routing hints for nested space browse links by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1344
#### Documentation
* docs(adr): ADR 0146 — distribute Android through our own F-Droid repository by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1326
#### Other Changes
* update contact address by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1327


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.2.3...v0.2.4

## v0.2.3 - 2026-12-01

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* feat: typed 409 send errors for insecure-device exclusion refusals by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1301
* update curve25519-dalek to mitigate RUSTSEC-2026-0620 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1305
* chore(web): upgrade cross-spawn to avoid CVE-2026-137197 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1317
#### Features
* feat(web): add a keyboard shortcut for the Favs toggle by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1297
* feat: advertise the effective media upload limit by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1292
* feat(web): save media through the share sheet in the iOS shell by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1304
#### Bug Fixes
* fix(ios): import in-memory UIImage shares such as Pocket Casts' episode card by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1309
#### Performance
* perf(store): turn off PostgreSQL JIT on Axon's connections by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1295
#### Documentation
* docs(agents): let a server PR carry the web projection its schema change forces by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1312
* docs(adr): ADR 0144 — serve the web client and the API under a configurable path by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1293
* docs(adr): ADR 0145 — notification settings for rooms and threads by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1299
#### Other Changes
* feat(server): expose each room's unread message count by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1311
* feat(web): mark rooms with unread messages that do not notify by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1314


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.2.2...v0.2.3

## v0.2.2 - 2026-11-28

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat: expose the joined space graph by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1251
* feat: add image dimensions and thumbnails at send time by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1268
* feat: add account-level insecure device exclusion by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1246
* feat: browse nested spaces through unjoined branches by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1264
* feat(api): report a redaction's arrival order on the row it redacted by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1276
* feat(web): send video and audio as their own kinds, with posters, dimensions and duration by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1281
* feat(web): navigate nested Matrix spaces by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1283
#### Bug Fixes
* fix(web): keep a jumped timeline paging forward on Firefox by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1265
* fix(web): keep ready previews when a link stays in the draft by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1267
* fix(web): focus the composer after picking a room from the list by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1274
* fix(web): let a receipt name a redaction folded onto a displayed event by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1277
* fix(tui): let a receipt name a redaction folded onto a displayed event by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1278


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.2.1...v0.2.2

## v0.2.1 - 2026-11-25

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* minor version bump on cookie to mitigate CVE 2026-0594 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1240
#### Features
* feat(server): send-media takes info, a client thumbnail and txn_id by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1241
* feat(tui): back off repeated sidebar hierarchy walk failures by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1253
* feat(api): announce re-decrypted timeline events over WebSocket by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1250
#### Bug Fixes
* fix(web): restore Page Up and Page Down in the room timeline by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1242
* fix(web): paste clipboard images in the Linux desktop shell by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1245
* fix(ios): pin the app's minimum iOS to 26.0, and move CI to Xcode 27 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1234
* fix: recover Linux desktop startup from incompatible WebKitGTK by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1244
#### Documentation
* docs: design streamed staged media uploads by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1249
#### Build and CI
* ci: reuse caches on self-hosted lint runner by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1252


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.2.0...v0.2.1

## v0.2.0 - 2026-11-23

<!-- Release notes generated using configuration in .github/release.yml at v0.2.0 -->

### What's Changed
#### Security
* fix: update ruma and url to address RUSTSEC-2026-0588 and RUSTSEC-2026-0592 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1229
* fix(web): keep percent-encoded ids out of telemetry routes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1216
* ci: run lint-and-clippy on a self-hosted runner when one is free (ADR 0141 pilot) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1226
#### Features
* feat(web): show decryption reasons and identity warnings by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1235
* feat(server): send video and audio as m.video and m.audio with their real mimetype by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1236
#### Performance
* feat(web): keep warm rooms live across room switches, with their names and thread roots by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1230
#### Documentation
* docs(adr): ADR 0142 — media metadata, thumbnails and posters at send time by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1214
#### Other Changes
* bump version to 0.2.0 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1225
* complete version bump to 0.2.0 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1228


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.31...v0.2.0

## v0.1.31 - 2026-11-22

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): play video and audio from stream tickets (ADR 0139 phase 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1190
* feat(server): report and resolve room member identity changes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1187
* feat(server): report changes to an account's own Matrix identity by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1193
* feat(web): play video and audio in the shells through an axon-media scheme (ADR 0139 phase 4) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1191
* feat(web): stream video and audio in the Linux shell through a loopback server by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1202
* fix(ios): skip sender previews for Matrix links by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1215
* feat(tui): show decryption reasons and identity changes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1204
#### Bug Fixes
* fix: hide spoilers in web room-list previews by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1198
#### Performance
* feat(deploy): use BBR congestion control for the stack's front doors by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1195
#### Documentation
* docs(adr): ADR 0141 — prefer the self-hosted CI runners when one is free by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1183
#### Build and CI
* ci: compile the Tauri shell crate on macOS for pull requests by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1199
#### Other Changes
* test(api): keep a minted ticket out of a test's assertion message by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1180


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.30...v0.1.31

## v0.1.30 - 2026-11-19

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(sync): verify stored room history once against the homeserver (ADR 0140 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1175
* feat(server): stream large video and audio from the homeserver (ADR 0139 phase 1) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1157
* feat(server): stream tickets for video and audio (ADR 0139 phase 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1174
#### Bug Fixes
* fix(web): restore automatic forward paging after a timeline jump by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1135
* fix(web): mark a room or thread read once a notification tap shows its newest message by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1145
* fix(web): say when a linked event cannot be opened by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1147
* fix(desktop): keep macOS from App Napping a backgrounded shell by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1159
* fix(sync): fill the holes limited syncs leave in room history (ADR 0140 step 1) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1143
* fix(web): recover link previews from large HTML heads by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1160
#### Documentation
* docs(adr): ADR 0139 — stream large video and audio by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1105
* docs: trim derivable directory layout and crates table from AGENTS.md by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1136
#### Build and CI
* ci(ios): reduce ios-sharing flakes on shared macOS runners by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1156
#### Other Changes
* minor tweak to fix prettier on install.md by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1134
* feat(web): link previews in edit mode (ADR 0132 delivery item 6) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1117
* feat(server): read linked events for Matrix-link cards (ADR 0138) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1141
* feat(web): Matrix-link cards built by the recipient (ADR 0138) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1144
* feat(server): resolve creator privilege and own level on /power_levels (ADR 0137, #324) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1155


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.29...v0.1.30

## v0.1.29 - 2026-11-17

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* feat(server): record why a message could not be decrypted (utd_reason) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1094
* fix(sync): record MismatchedSender as its own sender_trust verdict by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1102
* temporarily ignore picomatch security advisory until new version is available by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1127
#### Features
* feat(tui): paginate sidebar space membership by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1082
* feat(web): composer link previews (ADR 0132 PR 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1070
* feat(web): add /collapse and /expand timeline commands by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1095
* feat(web): add a copy text action to messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1099
* feat(web): make Favs independent and persist room-list preferences by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1118
#### Bug Fixes
* fix(web): stop iOS text autosizing on rotation by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1087
* fix(sync): one slow room no longer shuts the homeserver gate by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1083
* fix(sync): re-check backfilled UTDs whose key arrived during the page by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1096
* fix(web): keep a redacted thread root visible when hiding redacted events by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1098
* fix(tui): report recovery outcomes and retain them in /status by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1100
* fix(web): keep the Rooms button visible beside a long Account select by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1114
* docs(adr): ADR 0140 — fill the holes that limited syncs leave in room history by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1126
#### Performance
* feat(api): batch room-list previews in one request (#278) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1060
* feat(web): read room-list previews in batches behind the open room (#278) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1092
#### Documentation
* docs(adr): ADR 0132 § 8 — editing a message with link previews by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1069
* docs(adr): ADR 0137 — complete member list and resolved member roles by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1086
* docs(adr): ADR 0138 — previews of Matrix links, built by the recipient by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1097
* break out client notes by operating system and add instructions for spell-check in Linux by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1106
#### Build and CI
* ci: skip the Rust gate steps on pull requests that touch no Rust inputs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1064
* ci: run pre-push hook entries from CI by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1103
* ci(windows): show license, Axon icon and docs link in the NSIS installer by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1115
* ci(cross-build): build Linux release zips on ubuntu-22.04 (glibc 2.35 floor) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1113
#### Other Changes
* ci: build the Linux desktop app on ubuntu-22.04 for older glibc by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1104
* feat(server): link previews on an edit (ADR 0132 delivery item 5) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1116


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.28...v0.1.29

## v0.1.28 - 2026-11-12

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): Room Information shows typed metadata, homeserver aliases and member counts (ADR 0133 PR A) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1044
* feat(web): show this install's device-state ID in the Settings footer by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1051
* feat(web): Room Information pages a space's children, names unjoined ones and previews them (ADR 0133 PR B) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1055
* feat(web): build link previews on the device in the shell (ADR 0132) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1045
* feat(tui): refresh room information from detail notifications by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1061
#### Bug Fixes
* fix(web): handle unread space labels in demo recordings by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1053
* fix(web): keep the message action bar on one line with (edited) and long names by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1062
#### Performance
* feat(api): incremental room-list reads with a since cursor (ADR 0134) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1046
* feat(web): incremental room-list refreshes with a persisted cursor (ADR 0134) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1047
#### Documentation
* docs(adr): ADR 0136 — exclude non-cross-signed devices (MSC4153) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1063
#### Other Changes
* feat(smoke): demo corpus gains an unjoined space child and advertised aliases (ADR 0133) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1052


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.27...v0.1.28

## v0.1.27 - 2026-11-10

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* ignore rustsec-2026-0459 security vulnerability on libsqlite3-sys until upstream rust-sdk updates this dependency by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1026
#### Features
* feat(tui): apply live redactions to the open timeline by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1027
#### Performance
* feat(web): incremental device-state reads with a persisted cursor by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1023
#### Documentation
* docs(adr): composer link previews on every platform (ADR 0132) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1025
* docs(adr): web Room Information metadata and progressive discovery (ADR 0133) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1028
#### Build and CI
* build(ios): derive the expected URL scheme from tauri.conf.json by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1029


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.26...v0.1.27

## v0.1.26 - 2026-11-09

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): fill in a selected unjoined room from the homeserver's room summary (ADR 0128 step 4) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1003
* feat(tui): pick a device for SAS verification by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1004
#### Bug Fixes
* fix(shell): restore PDF previews in packaged apps by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1002
#### Performance
* fix(shell): ask for compressed responses in the shell transport by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/994
* fix(shell): keep a busy HTTP/2 connection alive on a slow link by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/999
* feat(api): incremental device-state reads with a since cursor by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1018
#### Build and CI
* build: print each distinct license text once in the THIRDPARTY notices by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/1006


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.25...v0.1.26

## v0.1.25 - 2026-11-08

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(server): discover unjoined space children from the homeserver hierarchy (ADR 0128 step 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/985
* feat(web): render a shared gallery caption once by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/987
* feat(tui): show pending invites in a /pending popup by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/986
* feat(ios): share photos with captions, sizing, and recovery by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/989
#### Build and CI
* ci(playwright): switch apt mirror after a stalled install attempt by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/988


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.24...v0.1.25

## v0.1.24 - 2026-11-06

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* bump vodozemac to moot RUSTSEC-2026-0445 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/979
#### Features
* feat(server): acquire homeserver room details and confirm known absence (ADR 0126 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/953
* feat(tui): join a room with /join by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/978
* feat(web): badge preference on push registration and Android read-room clearing (ADR 0129) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/973
* feat(ios): add text and rich-link Share Extension by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/962
#### Build and CI
* api-docs: fall back to most recent release with demo videos by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/972


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.23...v0.1.24

## v0.1.23 - 2026-11-05

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): replace standard emoji shortcodes while composing by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/952
* feat(server): badge and room-read pushes when an unread count falls (ADR 0129) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/963
#### Bug Fixes
* fix(search): fall back to plain words when a query is not valid syntax by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/965
#### Documentation
* ci(docs): fail the Pages build when a site link does not resolve by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/954
* docs(adr): ADR 0129, clear badges and read notifications on suspended phones by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/961
#### Dependencies
* refactor(web): remove tauri-plugin-http and the legacy shell transport toggle (ADR 0127 step 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/957
#### Build and CI
* ci(docs): fail the push gate on Liquid syntax in markdown by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/955


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.22...v0.1.23

## v0.1.22 - 2026-11-03

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(tui): present a 504 from leave or forget as still pending by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/928
* feat(web): turn on spell checking in the Linux shell by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/942
#### Bug Fixes
* fix(sync): re-decrypt a UTD whose key arrived before it was stored by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/940
#### Dependencies
* update async-executor with minor version bump by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/943
#### Other Changes
* test(api): pin the 504 for a membership call that times out by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/927


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.21...v0.1.22

## v0.1.21 - 2026-11-02

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): insert standard and custom emoji from the composer by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/894
* feat(api): add a paged space/hierarchy read (ADR 0128 step 1) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/925
* feat(web): present a 504 from an invite reject as still pending by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/926
#### Documentation
* escape documentation so jekyl won't choke on &#123;&#123;&#125;&#125; Markdown text when generating site docs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/924
#### Other Changes
* rescue lost ADR 0128 commit by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/922
* feat(web): route the shell's requests through the pooled transport (ADR 0127) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/918


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.20...v0.1.21

## v0.1.20 - 2026-11-01

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* update indirect dependency minimatch to mitigate CVE-2026-118764 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/902
#### Features
* feat(web): wait past axon's deadline on calls that have a longer one by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/900
* feat(web): present a 504 from leave or forget as still pending by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/901
* feat: retain inline emoji media references after pack changes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/895
* feat(ios): add shared sessions and durable incoming-share recovery by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/898
#### Documentation
* docs(adr): one shared HTTP client in the native shell (ADR 0127) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/892
#### Build and CI
* build(release): add axon-web, a package directory covering clients/web by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/911
#### Other Changes
* feat(web): pooled HTTP transport plugin for the native shell (ADR 0127) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/896


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.19...v0.1.20

## v0.1.19 - 2026-10-29

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(web): render bundled link preview images by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/877
* feat(tui): refresh an open /whereami popup by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/881
* feat(web): open attachment previews from compact cards by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/878
* feat(server): request guest access and server ACL state and publish room_details.changed by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/882
#### Bug Fixes
* fix(server): keep the sender-trust overlay watcher alive across subscription failures by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/883
#### Other Changes
* feat(server): feed the gateway's timeouts and server errors to the homeserver gate (ADR 0122 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/880


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.18...v0.1.19

## v0.1.18 - 2026-10-27

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Bug Fixes
* fix(server): report an upstream timeout as a 504 and split the receipt and typing timeouts by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/870
#### Documentation
* docs(adr): room detail acquisition, state coverage, and change notification (ADR 0126) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/847
#### Build and CI
* ci(web): retry the Playwright system package install when the mirror stalls by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/869


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.17...v0.1.18

## v0.1.17 - 2026-10-27

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* build(deps): bump compression-codecs for zstd 0.14 and drop stale advisory ignores by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/852
#### Features
* feat(web): flag unread messages in other accounts on the account selector by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/846
* feat(tui): filter /whereami members from the keyboard by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/848
* feat(server): generate opt-in homeserver link previews by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/851
#### Bug Fixes
* fix(web): copy a held timestamp's message text reliably on iOS by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/849
* fix(web): write the clipboard natively in the Tauri shell by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/850
#### Other Changes
* feat(sync): gate axon's background requests per homeserver (ADR 0122) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/836
* fix(sync): identify Axon to MAS with a User-Agent and logo, and re-register on metadata change by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/838


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.16...v0.1.17

## v0.1.16 - 2026-10-25

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* minor version bump on ctutils to resolve security vulnerability RUSTSEC-2026-0385 and RUSTSEC-2026-0381 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/814
* update zod and undici to address dependency alerts by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/830
#### Features
* feat(server): discover image packs and send standalone stickers by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/812
* feat(web): select custom emoji and send stickers from image packs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/813
* feat(tui): list /whereami members from the server projection by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/835
* feat(server): send bundled link previews with protected thumbnails by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/833
#### Documentation
* docs(server): give every OpenAPI operation a short title by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/831
#### Build and CI
* feat(api): build the web client when embed-web finds it missing or stale by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/829
#### Other Changes
* Chore/update ctutils by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/828
* manual tweak broke prettier--quick fix to restore CI by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/839


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.15...v0.1.16

## v0.1.15 - 2026-10-22

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* bump dompurify to address GHSA-cg2g-xh64-v4q7 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/807
#### Features
* feat(web): scope space rail to the selected account and badge unread counts by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/806
#### Bug Fixes
* fix: require a UTF8 database, and create or convert one in the Linux packages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/804
#### Documentation
* docs: slim the README and move operator reference into docs/ by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/805
#### Build and CI
* test(smoke): add a browser sign-in lane to the Matrix OAuth harness by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/802
#### Other Changes
* ci: let Release-plz be dispatched by hand by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/809


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.14...v0.1.15

## v0.1.14 - 2026-10-22

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix(deps): bump vite to 8.3.4 for the launch-editor advisories by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/786
#### Features
* feat: route APNs and FCM wakes for new messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/791
* feat(web): Markdown formatting shortcuts in the composer by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/795
* feat(web): render custom reaction images and names by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/796
* feat(server): expose custom reaction shortcodes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/797
#### Build and CI
* ci: silence the Postgres nightly's drop-if-exists notices by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/792
#### Other Changes
* stop tracking .envrc so it can be used for local env settings by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/793
* minor version bump on vitest to address code injection security hole by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/798


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.13...v0.1.14

## v0.1.13 - 2026-10-21

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* build(deps): bump webpki crates in the desktop shell for RUSTSEC-2026-0381/0382 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/783
* build(deps): bump webpki crates for RUSTSEC-2026-0381/0382/0383 by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/782
#### Features
* feat(server): serve custom reaction images through the media proxy by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/774
#### Bug Fixes
* fix: keep menus and tooltips inside narrow panes by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/776
* fix(smoke): follow the TUI's DM display names in the demo tour and report failures usefully by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/775
#### Build and CI
* ci: run the Postgres-backed ignored tests nightly on main by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/778


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.12...v0.1.13

## v0.1.12 - 2026-10-20

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(api): sign in to OAuth-only homeservers through the browser with the device grant by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/730
* feat(web): sign in through the homeserver's browser page by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/731
* feat: register device push tokens by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/734
#### Bug Fixes
* fix(deploy): give the Postgres containers a 256 MB /dev/shm by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/768
* fix(store): serve room thread summaries from a room-scoped index-only scan by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/764
#### Documentation
* docs(adr): guard the homeserver against axon's background load (ADR 0122) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/750


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.11...v0.1.12

## v0.1.11 - 2026-10-19

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat(tui): use server-calculated room display names by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/738
* feat(web): title unnamed rooms from the server's calculated display name by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/733
* feat(web): render bundled URL preview cards by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/740
#### Bug Fixes
* fix(ci): verify the axon.exe packed in the installer, not the one left on disk by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/736
* fix: prevent reply avatars from overlapping quoted text by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/739
* fix(web): re-send a read receipt the homeserver did not accept by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/751
* fix(tui): re-send a read receipt the homeserver did not accept by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/752
* fix(sync): back off and park a failing backfill room instead of re-paging it from the live end by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/746
#### Documentation
* docs(adr): add ADR 0120 for publishing to winget by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/737
#### Dependencies
* build(desktop): ignore the zbus 5 unmaintained advisories by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/748


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.10...v0.1.11

## v0.1.10 - 2026-10-15

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* fix: update rustls to the patched 0.23 release by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/714
#### Features
* feat(api): expose the SDK's calculated room display name by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/718
#### Bug Fixes
* fix(web): run the license listing through the pnpm that is running the build by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/722
#### Documentation
* docs: record remote push for suspended mobile clients by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/652
* docs: add a Fedora and RHEL install block to the README by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/712
* docs(adr): add ADR 0118 for room display names from the SDK by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/717
#### Build and CI
* ci(smoke): allow matrix-oauth suites to be dispatched by hand by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/707
* build(windows): sign executables and the installer with Azure Artifact Signing by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/719


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.9...v0.1.10

## v0.1.9 - 2026-10-13

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed

The biggest update is that the web client is now packaged with the Axon server, so you only need to install one package to have a complete, usable stack. This provides similar funtionality to the Docker stack we've been supporting for several months for users who want to run Axon natively rather than in Docker.

#### Features
* feat(web): open user information from timeline senders by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/680
* feat(api): serve the web client from the server binary by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/681
* feat(packaging): tell the operator about the web client and how to expose it by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/685
#### Bug Fixes
* fix(tui): derive room unread from the server's notification_count by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/676
* fix: bound database operations and prevent status queries from starving the server by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/616
* fix(api): keep the bootstrap token on screen until the operator continues by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/686
#### Documentation
* docs(adr): add ADR 0117 for Matrix OAuth browser sign-in by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/692
#### Build and CI
* fix(build): pin the bundle build id to the commit by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/675
* build: put the web client in the released server binaries by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/682
#### Other Changes
* create embed-web workflow as placeholder for testing by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/683


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.8...v0.1.9

## v0.1.8 - 2026-10-10

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Features
* feat: show local notifications for new messages by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/615
* feat(api): management token and bind routes (ADR 0109 step 4) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/640
* feat: badge the shell icon from the unread total (#637) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/644
* feat: cache authoritative room member counts by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/645
* feat(tui): render cached room metadata and member counts in /whereami by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/660
* refactor: name shell icon-badge support on Platform by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/648
#### Bug Fixes
* fix: reconcile cached room metadata redactions by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/636
* fix(web): fetch thread roots six at a time, not all at once by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/665
* fix(web): wrap long error banners and record failed requests by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/664
* fix: give the Windows taskbar badge an accessible name by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/651
#### Build and CI
* ci: cancel superseded lint-and-clippy runs on PRs by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/650
#### Other Changes
* add link to Apple App Store install by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/649


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.7...v0.1.8

## v0.1.7 - 2026-10-07

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* minor version bump to address security advisory on source-map-js by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/629
#### Features
* feat(web): linked sign-ins with Unlink in Settings (ADR 0109 step 3) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/617
* feat: expose typed cached room metadata by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/626


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.6...v0.1.7

## v0.1.6 - 2026-10-05

<!-- Release notes generated using configuration in .github/release.yml at main -->

### What's Changed
#### Security
* feat(api): management gate, step-up, and identity list/unbind (ADR 0109 step 2) by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/594
#### Bug Fixes
* fix(search): sort all matches before pagination by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/599
* fix(web): request search ordering before pagination by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/600
* fix(tui): support server search ordering and initial sort choices by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/601
#### Build and CI
* fix(ci): release-plz skips the release PR job when main has moved on by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/597
* fix(ci): release-notes ignores the 404 body when no release is published yet by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/596
* build: take every bundle's version from the Cargo release version by @ajkessel in https://github.com/matrix-axon/matrix-axon/pull/595


**Full Changelog**: https://github.com/matrix-axon/matrix-axon/compare/v0.1.5...v0.1.6
