# ADR 0146 — Distribute the Android app through our own F-Droid repository

**Status:** Accepted.

## Context

The Android app (ADR 0102) reaches users through a Google Play beta.
We also want people to install and update it with an F-Droid client.

`docs/install.md` links to `app-universal-release-signed.apk` on the latest GitHub Release.
That link returns 404: the file was attached by hand to v0.1.3 and v0.1.4 only.
No workflow builds a signed Android artifact.
`android-build.yml` builds an unsigned bundle on purpose, and ADR 0110 leaves both release signing in CI and the key for a directly downloaded APK undecided.

### Three ways onto an F-Droid client

**f-droid.org** builds every app from source.
Its [inclusion policy](https://f-droid.org/docs/Inclusion_Policy/) forbids Firebase, which `remote-push/android` depends on unconditionally for the pushes of ADR 0113.
Listing there needs a second build flavour without Firebase, which would have no background notifications unless we also built another transport.
It also needs a `versionCode` that can be read from the source, where ours is derived at build time, and a build recipe that survives a generated `gen/android`.

**IzzyOnDroid** takes the developer's APK, but its [inclusion policy](https://izzyondroid.org/docs/general/AppInclusionPolicy/) rejects apps created in part by generative AI tools.
AI co-author trailers are on a large share of the recent commits to `main`.

**A repository of our own** is static files and a signed index, made by `fdroid update` from APKs we supply.
A user adds its URL to their F-Droid client once.
Nobody reviews it, and the app ships as we build it.

### What a signature commits us to

Android installs an update only when it is signed with the same key as the installed app.
A key that signs a directly distributed APK cannot be reset by anyone: if it is lost, every user must uninstall and reinstall.
The Play upload key (ADR 0110) is different, because Google can register a replacement for it.

## Decision

### 1. Our own repository, and no other listing for now

We publish an F-Droid repository that we run.
Submitting to f-droid.org is left for later, if users ask for it.

### 2. A distribution key separate from the Play upload key

Directly distributed APKs are signed with a new key used for nothing else.
It is made as ADR 0110 makes the upload key: RSA 4096, PKCS12, valid 25 years, outside the repository, and backed up away from the machine that made it.
It was generated on 2026-12-01, as the single entry `axon-dist` of a PKCS12 keystore, and its certificate's SHA-256 fingerprint is `a876c2356563fcdd40e82ffacbf04524dbab48f0e0ce74ae9af1a9e0c68ffa15`.
That fingerprint is committed to the release workflow (decision 3) and to the index repository (decision 5) when they are written, so that neither will publish an APK signed by anything else.

The upload key stays the key for bundles sent to Play.
Reusing it would tie a key we can never replace to one whose replacement is routine, and would put the same secret to two uses.

The APKs on v0.1.3, v0.1.4, v0.2.2 and v0.2.3 are signed with an earlier key (certificate SHA-256 `100ed390e3b2ffc171482f0b9078a0d7e8ca8b44c91536f92814f9ac99cd1aab`).
Anyone who installed one has to uninstall it once.
Between them those four files had nine downloads by 2026-12-03.
The first APK signed with the distribution key was attached to v0.2.4 by hand.

### 3. A tag builds, signs and attaches the APK

A new workflow, `android-release.yml`, runs on `v*` tags, the tags release-plz makes (ADR 0106).
`beta-*` and `alpha-*` tags do not publish an Android build.

It builds the arm64 APK with `scripts/package-android.sh --target aarch64`, signs it with `scripts/sign-apk.sh`, and attaches the result to the GitHub Release as `app-universal-release-signed.apk`.
The name is the one `docs/install.md` already links to, although the file holds arm64 code only.

Those are three jobs, because the distribution key can never be replaced:

- **Build** produces an unsigned APK. It runs every npm, Cargo and Gradle dependency of the app, with no key on the machine. It restores no caches.
- **Sign** signs and checks that APK, running none of those dependencies. The keystore, its password and its alias are secrets of the `release-signing` environment, which only a `v*` tag may enter, and this is the only job in it.
  Each run also waits there for a repository admin's approval: a tag push runs the tagged commit's workflow and scripts, and nothing limits who may push a `v*` tag.
- **Release** attaches the file, with a third-party action and none of our secrets.

The split keeps the key from a dependency that goes bad. It does not keep such a dependency out of the APK being signed.

- `google-services.json` is a repository secret, base64-encoded, and written into `clients/web/src-tauri/` at build time.
  It is not a credential: it holds the Firebase project's identifiers and a client API key, all of which the Google services plugin compiles into every APK we publish.
  It is a secret only because the file is gitignored and the build needs a copy.
  The credential that matters for push is the service-account key the server sends with (ADR 0113), which no build ever sees.
- The jobs run on GitHub's hosted runners only. ADR 0141's self-hosted runners persist between jobs and are shared with other work, so a signing key does not go to them.
- A missing `google-services.json` fails the build. The packaging script carries on without it, which would ship an app that silently cannot register for push.
- Before anything is attached, the signed APK's certificate is compared with a SHA-256 fingerprint committed to the workflow, and a mismatch fails the job.
- `versionCode` stays the value Tauri derives from the version (0.2.3 is 2003).

A pull request that touches the workflow or the scripts it builds, signs and checks with, or a run by hand, rehearses it: the same build, signing and checks with a key made for that run and a placeholder `google-services.json`, attaching nothing.
No secret is involved, and the signing path is exercised before a release depends on it.

The workflow does not manage the Release, only the file on it.
It attaches the file with `softprops/action-gh-release`, in the `github-release-<ref>` concurrency group that `cross-build.yml` and `package.yml` use, because ADR 0106 leaves the Release to the tag workflows.
It tolerates either order.
If the Release is already there, the draft or the one `release-notes.yml` has published, the file is added to it.
If this workflow finishes first, the action creates the Release, and `release-notes.yml` later finds it and fills in its notes if the body is empty (ADR 0108).

### 4. Restricting the Firebase API key

The key inside `google-services.json` is restricted in Google Cloud Console to the package name `org.matrixaxon.axon` and the SHA-1 of each certificate that signs the app.
A key restricted by certificate rejects requests from an app signed by a key it has not been told about, so the distribution key's SHA-1 is added next to Play's before the first release.
The SHA-1 that counts for Play is the one of its app signing certificate, shown in Play Console under App integrity, and not the upload key's: Play re-signs what it delivers.
That one was missing from the restriction when it was first checked, and Firebase refused a request carrying it (HTTP 403) until it was added.
The console's labels are not enough: a later Play build was signed by a certificate other than the one labelled as the app signing key, and could not register.
The release check and `package-android.sh --upload` now read the certificate from the signed APK and ask Firebase whether it is accepted.

### 5. A separate repository publishes the F-Droid index

`matrix-axon/fdroid` holds the listing text and images, the `fdroid` configuration without its secrets, and one workflow.
It serves the result from its own GitHub Pages site.

It is separate because an Actions deployment replaces a whole Pages site, and this repository's site is already built by `api-docs.yml`.

The workflow runs on a schedule and by hand.
It takes the three newest published releases from v0.2.4 on that carry the APK, checks each signing certificate against the committed fingerprint, runs `fdroid update`, and deploys the output.
Earlier releases carry APKs signed with the earlier key (decision 2) and are not looked at; any other unexpected certificate fails the run, and the site keeps its last index.
No APK is committed to git.
A release published before its APK is attached is picked up on a later run.

It pulls rather than being told, so that neither repository holds a credential for the other.
GitHub disables a public repository's scheduled workflows after 60 days without repository activity.
The workflow therefore commits a record of what it published whenever that changes, and an empty commit after 45 days without one, so that a long gap between releases does not stop it ([issue 1337](https://github.com/matrix-axon/matrix-axon/issues/1337)).

### 6. The index key

The repository index has its own key, made by `fdroid init`.
Its keystore and passwords are secrets of an environment in `matrix-axon/fdroid` that only its default branch may enter.

F-Droid's [setup guide](https://f-droid.org/docs/Setup_an_F-Droid_App_Repo/) advises keeping repository keys off public servers.
We accept storing it as an Actions secret in exchange for publishing without a person in the loop.
Whoever holds both that key and the ability to serve the repository URL could describe a different APK to users, but Android would still refuse it as an update unless it carried the distribution key.
A new install has no such protection.

### 7. The repository URL

The repository is served from `https://fdroid.matrixaxon.org/fdroid/repo`, a host name under `matrixaxon.org`, a domain the project has registered.
Users store the URL and the index key's fingerprint, so changing either means asking each of them to add the repository again.
Putting our own name in the URL keeps that from being tied to GitHub: the Pages site can move to other hosting, and the record behind the name be repointed, without a user noticing.

- The name is a subdomain, so the domain's apex stays free for a project site.
- The path is the conventional `/fdroid/repo`; `fdroid.link`, which the add-repository links go through, warns that any other address might be malformed.
- A CNAME record points `fdroid.matrixaxon.org` at `matrix-axon.github.io`, and the `fdroid` repository's Pages settings name that host and enforce HTTPS.
- The domain is verified for the `matrix-axon` organisation in GitHub, so nobody else can claim a name under it for their own Pages site.
- `repo_url` in the repository's `fdroid` configuration is that address, and `docs/install.md` gives it to users.

### 8. Developer verification

The new distribution key is registered under `org.matrixaxon.axon` with Google's [developer verification](https://developer.android.com/developer-verification), alongside the keys Play already uses.
Enforcement began on 2026-09-30 in Brazil, Indonesia, Singapore and Thailand, with wider rollout announced for 2027.

## Consequences

- Each release produces an installable APK, and F-Droid users are offered it without anyone doing anything by hand.
- The broken download link in `docs/install.md` starts working with the first release made this way.
- A Play install and a direct or F-Droid install have different signatures and the same package name. A device holds one or the other, and moving between them means uninstalling.
- We have two more keys to keep: the distribution key and the index key. Losing the first strands every install.
- The F-Droid build is the Play build apart from its signature, so it includes Firebase and uses the same push configuration.
- A later f-droid.org listing is not blocked, but its build would be signed differently unless it is made reproducible and published under the distribution key.
- Not covered: f-droid.org, a build without Firebase, reproducible builds, and ABIs other than arm64.
