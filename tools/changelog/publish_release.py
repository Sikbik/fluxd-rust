#!/usr/bin/env python3
"""Create, update, and publish the GitHub Release for a push to main.

Supports a two-phase safe release lifecycle:
1. `--draft`: validates `VERSION` and `CHANGELOG.md`, ensures tag `v<VERSION>` does not already
   point to another commit, and creates (or idempotently reuses) a draft GitHub Release targeting
   `GITHUB_SHA`.
2. `--finalize`: after every platform binary archive and `SHA256SUMS.txt` have been built and
   uploaded to the draft release, verifies the draft release metadata and attached assets and
   marks the release published (`draft: false`, `make_latest: "true"`).

Idempotent on re-runs of the same commit. Refuses to move or reuse a tag that already points to
another commit.

Standard library only, and no syntax newer than Python 3.8.
"""

import argparse
import http.client
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import changelog  # noqa: E402

COMMIT_RE = re.compile(r"\A[0-9a-f]{40}\Z")
REPO_RE = re.compile(r"\A[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\Z")
MAX_DRAFT_SCAN_PAGES = 5


class PublishError(Exception):
    """A release tag or GitHub Release could not be safely published."""


def github_client(repository, token, api_url="https://api.github.com"):
    base = (api_url or "https://api.github.com").rstrip("/") + "/repos/" + repository + "/"
    headers = {
        "Authorization": "Bearer " + token,
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "fluxd-changelog-release",
    }

    def request(method, path, payload=None):
        data = None
        req_headers = dict(headers)
        if payload is not None:
            data = json.dumps(payload).encode("utf-8")
            req_headers["Content-Type"] = "application/json"
        req = urllib.request.Request(base + path, data=data, headers=req_headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=30) as response:
                raw = response.read().decode("utf-8")
                return response.status, (json.loads(raw) if raw else {})
        except urllib.error.HTTPError as error:
            raw = error.read().decode("utf-8", errors="replace")
            try:
                body = json.loads(raw) if raw else {}
            except ValueError:
                body = {"message": raw}
            return error.code, body

    return request


def resolve_tag_commit(api, tag):
    """Return the commit SHA `tag` points to, or None if the tag does not exist."""
    quoted = urllib.parse.quote(tag, safe="")
    status, data = api("GET", "git/ref/tags/" + quoted)
    if status == 404:
        return None
    if status != 200:
        raise PublishError("GitHub returned %d when checking tag %s: %s" % (status, tag, data.get("message", data)))

    obj = data.get("object") or {}
    obj_type = obj.get("type")
    obj_sha = obj.get("sha")
    for _ in range(5):
        if obj_type == "commit" and isinstance(obj_sha, str):
            return obj_sha
        if obj_type == "tag" and isinstance(obj_sha, str):
            tag_status, tag_data = api("GET", "git/tags/" + obj_sha)
            if tag_status != 200:
                raise PublishError("GitHub returned %d reading annotated tag %s" % (tag_status, tag))
            obj = tag_data.get("object") or {}
            obj_type = obj.get("type")
            obj_sha = obj.get("sha")
            continue
        break
    raise PublishError("Tag %s does not resolve to a commit (type=%r)" % (tag, obj_type))


def release_exists(api, tag):
    """Return the existing published release dict for `tag`, or None when not found."""
    quoted = urllib.parse.quote(tag, safe="")
    status, data = api("GET", "releases/tags/" + quoted)
    if status == 404:
        return None
    if status == 200:
        return data
    raise PublishError("GitHub returned %d when checking release %s: %s" % (status, tag, data.get("message", data)))


def find_draft_release(api, tag):
    """Return an existing draft release dict whose `tag_name == tag`, or None."""
    for page in range(1, MAX_DRAFT_SCAN_PAGES + 1):
        status, data = api("GET", "releases?per_page=100&page=%d" % page)
        if status != 200:
            raise PublishError(
                "GitHub returned %d listing releases for draft %s: %s"
                % (status, tag, _format_api_error(data) if isinstance(data, dict) else data)
            )
        if not isinstance(data, list) or not data:
            return None
        for release in data:
            if isinstance(release, dict) and release.get("draft") and release.get("tag_name") == tag:
                return release
        if len(data) < 100:
            return None
    return None


def _format_api_error(data):
    if not isinstance(data, dict):
        return "%s" % data
    message = data.get("message", data)
    details = data.get("errors")
    if details:
        return "%s (%s)" % (message, details)
    return "%s" % message


def publish(ref, sha, version_text, changelog_text, api, say=print, draft=False):
    """Validate and create (or reuse) the GitHub Release for `main` at `sha`.

    When `draft=True`, creates or updates a draft release so platform binaries and
    `SHA256SUMS.txt` can be built and uploaded before `finalize_release` publishes it.
    """
    if ref != "refs/heads/main":
        raise PublishError("Release tags may only be published from refs/heads/main (got %r)" % ref)
    if not COMMIT_RE.match(sha or ""):
        raise PublishError("GITHUB_SHA must be a full 40-character commit SHA (got %r)" % sha)

    errors = changelog.validate(version_text, changelog_text)
    if errors:
        raise PublishError("Changelog validation failed: " + "; ".join(errors))

    sections, _ = changelog.parse_changelog(changelog_text)
    section = sections[0]
    tag = section.tag

    existing_commit = resolve_tag_commit(api, tag)
    if existing_commit is not None:
        if existing_commit != sha:
            raise PublishError(
                "Tag %s already exists at commit %s, not %s. Bump VERSION and add a new entry in CHANGELOG.md before merging to main."
                % (tag, existing_commit[:12], sha[:12])
            )
        existing_release = release_exists(api, tag)
        if existing_release is not None:
            url = existing_release.get("html_url", "")
            release_id = existing_release.get("id")
            is_draft = bool(existing_release.get("draft", False))
            say("Release %s already exists for commit %s (%s)." % (tag, sha[:12], url))
            return {
                "tag": tag,
                "name": section.release_name,
                "url": url,
                "created": False,
                "draft": is_draft,
                "release_id": release_id,
            }

    if draft:
        existing_draft = find_draft_release(api, tag)
        if existing_draft is not None:
            release_id = existing_draft.get("id")
            if not isinstance(release_id, int) or release_id <= 0:
                raise PublishError("Existing draft release for %s is missing a valid numeric id" % tag)
            needs_update = (
                existing_draft.get("target_commitish") != sha
                or existing_draft.get("name") != section.release_name
                or existing_draft.get("body") != section.body
            )
            url = existing_draft.get("html_url", "")
            if needs_update:
                patch_payload = {
                    "tag_name": tag,
                    "target_commitish": sha,
                    "name": section.release_name,
                    "body": section.body,
                    "draft": True,
                    "prerelease": False,
                }
                patch_status, patch_data = api("PATCH", "releases/%d" % release_id, patch_payload)
                if patch_status != 200:
                    raise PublishError(
                        "GitHub returned %d updating draft release %s: %s"
                        % (patch_status, tag, _format_api_error(patch_data))
                    )
                url = patch_data.get("html_url", url)
            say("Reusing existing draft GitHub Release %s at commit %s (%s)." % (section.release_name, sha[:12], url))
            return {
                "tag": tag,
                "name": section.release_name,
                "url": url,
                "created": False,
                "draft": True,
                "release_id": release_id,
            }

    payload = {
        "tag_name": tag,
        "target_commitish": sha,
        "name": section.release_name,
        "body": section.body,
        "draft": bool(draft),
        "prerelease": False,
    }
    if not draft:
        payload["make_latest"] = "true"

    status, data = api("POST", "releases", payload)
    if status in (200, 201):
        url = data.get("html_url", "")
        release_id = data.get("id")
        if draft:
            say("Created draft GitHub Release %s at commit %s (%s)." % (section.release_name, sha[:12], url))
        else:
            say("Published GitHub Release %s at commit %s (%s)." % (section.release_name, sha[:12], url))
        return {
            "tag": tag,
            "name": section.release_name,
            "url": url,
            "created": True,
            "draft": bool(draft),
            "release_id": release_id,
        }

    if status == 422:
        settled_commit = resolve_tag_commit(api, tag)
        if settled_commit is not None and settled_commit != sha:
            raise PublishError(
                "Tag %s already exists at commit %s, not %s. Bump VERSION and add a new entry in CHANGELOG.md before merging to main."
                % (tag, settled_commit[:12], sha[:12])
            )
        settled_release = release_exists(api, tag)
        if settled_commit == sha and settled_release is not None:
            url = settled_release.get("html_url", "")
            say("Release %s already exists for commit %s (%s)." % (tag, sha[:12], url))
            return {
                "tag": tag,
                "name": section.release_name,
                "url": url,
                "created": False,
                "draft": bool(settled_release.get("draft", False)),
                "release_id": settled_release.get("id"),
            }

    raise PublishError(
        "GitHub returned %d creating release %s: %s" % (status, tag, _format_api_error(data))
    )


def finalize_release(ref, sha, tag, release_id, api, say=print):
    """Publish a verified draft GitHub Release after all build artifacts have been uploaded."""
    if ref != "refs/heads/main":
        raise PublishError("Releases may only be finalized from refs/heads/main (got %r)" % ref)
    if not COMMIT_RE.match(sha or ""):
        raise PublishError("GITHUB_SHA must be a full 40-character commit SHA (got %r)" % sha)
    if not tag or not isinstance(tag, str):
        raise PublishError("RELEASE_TAG is required to finalize a draft release")
    try:
        numeric_id = int(release_id)
    except (TypeError, ValueError):
        raise PublishError("RELEASE_ID must be a positive integer (got %r)" % (release_id,))
    if numeric_id <= 0:
        raise PublishError("RELEASE_ID must be a positive integer (got %r)" % (release_id,))

    existing_commit = resolve_tag_commit(api, tag)
    if existing_commit is not None and existing_commit != sha:
        raise PublishError(
            "Tag %s already exists at commit %s, not %s; refusing to finalize draft release."
            % (tag, existing_commit[:12], sha[:12])
        )

    status, release = api("GET", "releases/%d" % numeric_id)
    if status != 200 or not isinstance(release, dict):
        raise PublishError(
            "GitHub returned %d loading draft release %d: %s"
            % (status, numeric_id, _format_api_error(release))
        )

    if release.get("tag_name") != tag:
        raise PublishError(
            "Draft release %d has tag %r, expected %r"
            % (numeric_id, release.get("tag_name"), tag)
        )
    if release.get("target_commitish") and release.get("target_commitish") != sha:
        raise PublishError(
            "Draft release %d targets commit %r, expected %s"
            % (numeric_id, release.get("target_commitish"), sha)
        )

    name = release.get("name") or tag
    url = release.get("html_url", "")
    if not release.get("draft", False):
        say("Release %s is already published (%s)." % (name, url))
        return {
            "tag": tag,
            "name": name,
            "url": url,
            "published": False,
            "release_id": numeric_id,
        }

    assets = release.get("assets") or []
    asset_names = [a.get("name", "") for a in assets if isinstance(a, dict)]
    has_checksums = "SHA256SUMS.txt" in asset_names
    has_archive = any(asset_name.endswith(".tar.gz") for asset_name in asset_names)
    if not has_checksums or not has_archive:
        raise PublishError(
            "Refusing to publish draft release %s (id=%d): expected at least one .tar.gz archive and SHA256SUMS.txt, found assets %r"
            % (tag, numeric_id, asset_names)
        )

    patch_status, patch_data = api(
        "PATCH",
        "releases/%d" % numeric_id,
        {
            "draft": False,
            "prerelease": False,
            "make_latest": "true",
        },
    )
    if patch_status != 200:
        raise PublishError(
            "GitHub returned %d publishing draft release %s (id=%d): %s"
            % (patch_status, tag, numeric_id, _format_api_error(patch_data))
        )

    final_url = patch_data.get("html_url", url) if isinstance(patch_data, dict) else url
    say("Published verified GitHub Release %s at commit %s (%s)." % (name, sha[:12], final_url))
    return {
        "tag": tag,
        "name": name,
        "url": final_url,
        "published": True,
        "release_id": numeric_id,
    }


def _build_parser():
    parser = argparse.ArgumentParser(description="Create or finalize a GitHub Release from VERSION and CHANGELOG.md.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--draft",
        action="store_true",
        help="Create or reuse a draft GitHub Release before uploading build binaries",
    )
    mode.add_argument(
        "--finalize",
        action="store_true",
        help="Mark an existing draft GitHub Release published after all artifacts succeed",
    )
    return parser


def main(argv=None, environment=os.environ, api_factory=github_client):
    args = _build_parser().parse_args([] if argv is None else argv)

    repository = environment.get("GITHUB_REPOSITORY", "")
    if not REPO_RE.match(repository):
        print("::error::GITHUB_REPOSITORY is missing or invalid (%r)" % repository)
        return 1
    token = environment.get("GH_TOKEN", "")
    if not token:
        print("::error::GH_TOKEN is required to publish a release")
        return 1

    api = api_factory(repository, token, environment.get("GITHUB_API_URL") or "https://api.github.com")

    if args.finalize:
        try:
            result = finalize_release(
                environment.get("GITHUB_REF", ""),
                environment.get("GITHUB_SHA", ""),
                environment.get("RELEASE_TAG", ""),
                environment.get("RELEASE_ID", ""),
                api,
            )
        except PublishError as error:
            print("::error::%s" % error)
            return 1
        except (urllib.error.URLError, http.client.HTTPException, OSError, ValueError) as error:
            print("::error::Could not reach GitHub to finalize release: %s" % error)
            return 1

        summary_path = environment.get("GITHUB_STEP_SUMMARY")
        if summary_path:
            action = "Published" if result["published"] else "Already published"
            lines = [
                "## %s: %s" % (action, result["name"]),
                "",
                "- Tag: `%s`" % result["tag"],
                "- Commit: `%s`" % environment.get("GITHUB_SHA", ""),
            ]
            if result["url"]:
                lines.append("- Release: %s" % result["url"])
            with open(summary_path, "a", encoding="utf-8") as handle:
                handle.write("\n".join(lines) + "\n")
        return 0

    version_text = changelog.read_file_optional("VERSION")
    changelog_text = changelog.read_file_optional("CHANGELOG.md")

    try:
        result = publish(
            environment.get("GITHUB_REF", ""),
            environment.get("GITHUB_SHA", ""),
            version_text,
            changelog_text,
            api,
            draft=args.draft,
        )
    except PublishError as error:
        print("::error::%s" % error)
        return 1
    except (urllib.error.URLError, http.client.HTTPException, OSError, ValueError) as error:
        print("::error::Could not reach GitHub to publish release: %s" % error)
        return 1

    output_path = environment.get("GITHUB_OUTPUT")
    if output_path:
        with open(output_path, "a", encoding="utf-8") as handle:
            handle.write("tag=%s\n" % result["tag"])
            handle.write("created=%s\n" % ("true" if result["created"] else "false"))
            handle.write("draft=%s\n" % ("true" if result["draft"] else "false"))
            handle.write("release_id=%s\n" % ("" if result["release_id"] is None else result["release_id"]))

    summary_path = environment.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        if result["draft"]:
            action = "Created draft" if result["created"] else "Reused draft"
        else:
            action = "Published" if result["created"] else "Already published"
        lines = [
            "## %s: %s" % (action, result["name"]),
            "",
            "- Tag: `%s`" % result["tag"],
            "- Commit: `%s`" % environment.get("GITHUB_SHA", ""),
        ]
        if result["url"]:
            lines.append("- Release: %s" % result["url"])
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
