#!/usr/bin/env python3
"""Create the git tag and GitHub Release for a push to main.

Reads `VERSION` and `CHANGELOG.md`, validates them, checks whether tag
`v<VERSION>` already exists, and publishes the GitHub Release pointing at this
exact commit (`GITHUB_SHA`).

Idempotent on re-runs of the same commit: if `v<VERSION>` already points to
`GITHUB_SHA` and its GitHub Release exists, exits 0 without changing anything.
Refuses to move or reuse a tag that already points to another commit.

Standard library only, and no syntax newer than Python 3.8.
"""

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
    """Return the existing release dict for `tag`, or None when not found."""
    quoted = urllib.parse.quote(tag, safe="")
    status, data = api("GET", "releases/tags/" + quoted)
    if status == 404:
        return None
    if status == 200:
        return data
    raise PublishError("GitHub returned %d when checking release %s: %s" % (status, tag, data.get("message", data)))


def _format_api_error(data):
    message = data.get("message", data)
    details = data.get("errors")
    if details:
        return "%s (%s)" % (message, details)
    return "%s" % message


def publish(ref, sha, version_text, changelog_text, api, say=print):
    """Validate and publish the GitHub Release for `main` at `sha`."""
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
            say("Release %s already exists for commit %s (%s)." % (tag, sha[:12], url))
            return {"tag": tag, "name": section.release_name, "url": url, "created": False}

    payload = {
        "tag_name": tag,
        "target_commitish": sha,
        "name": section.release_name,
        "body": section.body,
        "draft": False,
        "prerelease": False,
        "make_latest": "true",
    }
    status, data = api("POST", "releases", payload)
    if status in (200, 201):
        url = data.get("html_url", "")
        say("Published GitHub Release %s at commit %s (%s)." % (section.release_name, sha[:12], url))
        return {"tag": tag, "name": section.release_name, "url": url, "created": True}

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
            return {"tag": tag, "name": section.release_name, "url": url, "created": False}

    raise PublishError(
        "GitHub returned %d creating release %s: %s" % (status, tag, _format_api_error(data))
    )


def main(environment=os.environ, api_factory=github_client):
    repository = environment.get("GITHUB_REPOSITORY", "")
    if not REPO_RE.match(repository):
        print("::error::GITHUB_REPOSITORY is missing or invalid (%r)" % repository)
        return 1
    token = environment.get("GH_TOKEN", "")
    if not token:
        print("::error::GH_TOKEN is required to publish a release")
        return 1

    version_text = changelog.read_file_optional("VERSION")
    changelog_text = changelog.read_file_optional("CHANGELOG.md")
    api = api_factory(repository, token, environment.get("GITHUB_API_URL") or "https://api.github.com")

    try:
        result = publish(
            environment.get("GITHUB_REF", ""),
            environment.get("GITHUB_SHA", ""),
            version_text,
            changelog_text,
            api,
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

    summary_path = environment.get("GITHUB_STEP_SUMMARY")
    if summary_path:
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
    sys.exit(main())
