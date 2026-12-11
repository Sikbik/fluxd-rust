#!/usr/bin/env python3
"""Validate, bump, inspect, and extract fluxd-rust changelog releases.

`VERSION` holds the product release version (`MAJOR.MINOR.PATCH`), and
`CHANGELOG.md` holds user-facing release notes in reverse chronological order:

    # Changelog

    ## [0.2.0] - 2026-12-15 - Short Release Title

    Version 0.2.0 ...

    ### Added

    - **Area:** Plain-English description for node operators.

Standard library only, and no syntax newer than Python 3.8.
"""

import argparse
import datetime
import json
import os
import re
import subprocess
import sys

SEMVER_RE = re.compile(r"\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")
ISO_DATE_RE = re.compile(r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}\Z")
HEADING_RE = re.compile(
    r"\A## \[(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\] - (\d{4}-\d{2}-\d{2}) - (.+)\Z"
)
SUBSECTIONS = ("Added", "Updated", "Fixed", "Removed")
SUBSECTION_ORDER = {name: index for index, name in enumerate(SUBSECTIONS)}

# Style and voice guards for operator-facing release notes.
EM_OR_EN_DASH_RE = re.compile(r"[\u2013\u2014]")
SPACED_DOUBLE_HYPHEN_RE = re.compile(r"(?:^|\s)--(?:\s|$)")
EMOJI_RE = re.compile(
    "["
    "\U0001F300-\U0001FAFF"
    "\U00002600-\U000027BF"
    "\U0000FE0F"
    "\U0000200D"
    "]"
)
PLACEHOLDER_RE = re.compile(r"\b(?:TODO|TBD|WIP|FIXME|XXX)\b|<[A-Za-z][^>\n]*>")
INTERNAL_JARGON_RE = re.compile(
    r"\b(?:"
    r"PR\s*#\d+|"
    r"pull request\s*#\d+|"
    r"commit\s+[0-9a-f]{7,40}|"
    r"tokio|serde|ratatui|clippy|rustfmt|github actions|cargo\.lock"
    r")\b",
    re.IGNORECASE,
)
AI_CLICHE_RE = re.compile(
    r"\b(?:"
    r"delve|delves|delved|delving|"
    r"streamline|streamlines|streamlined|streamlining|"
    r"seamless|seamlessly|"
    r"empower|empowers|empowered|empowering|"
    r"elevate|elevates|elevated|elevating|"
    r"robust|holistic|cutting-edge|"
    r"game-changer|game-changing|"
    r"revolutionize|revolutionizes|revolutionized|revolutionizing|"
    r"supercharge|supercharges|supercharged|supercharging|"
    r"tapestry|"
    r"foster|fosters|fostered|fostering"
    r")\b",
    re.IGNORECASE,
)

# Paths whose changes usually represent product behavior rather than CI or docs.
PRODUCT_PATH_PREFIXES = ("crates/", "Dockerfile", "docker-compose.yml", "contrib/")


class ReleaseSection:
    """One parsed version entry from CHANGELOG.md."""

    def __init__(self, version, semver, date_str, date_value, title, line, raw_lines):
        self.version = version
        self.semver = semver
        self.date_str = date_str
        self.date_value = date_value
        self.title = title
        self.line = line
        self.raw_lines = raw_lines

    @property
    def tag(self):
        return "v" + self.version

    @property
    def release_name(self):
        return "%s - %s" % (self.tag, self.title)

    @property
    def body(self):
        return "\n".join(self.raw_lines).strip()


def parse_semver(text):
    """Parse strict MAJOR.MINOR.PATCH into a 3-int tuple, or return None."""
    if not isinstance(text, str):
        return None
    match = SEMVER_RE.match(text.strip())
    if not match:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def format_semver(parts):
    return "%d.%d.%d" % parts


def parse_version_file(text):
    """Read VERSION contents; returns (version_str, semver_tuple, error_or_None)."""
    if text is None:
        return None, None, "VERSION file is missing"
    lines = [line for line in text.splitlines() if line.strip()]
    if len(lines) != 1:
        return None, None, "VERSION must contain a single MAJOR.MINOR.PATCH line"
    raw = lines[0].strip()
    parsed = parse_semver(raw)
    if parsed is None:
        return None, None, "VERSION %r is not strict MAJOR.MINOR.PATCH (no leading 'v' or leading zeros)" % raw
    return raw, parsed, None


def bump_semver(current_str, target):
    """Compute the next version from current_str and patch|minor|major|X.Y.Z."""
    current = parse_semver(current_str)
    if current is None:
        raise ValueError("Current version %r is not valid MAJOR.MINOR.PATCH" % current_str)
    major, minor, patch = current
    if target == "patch":
        return format_semver((major, minor, patch + 1))
    if target == "minor":
        return format_semver((major, minor + 1, 0))
    if target == "major":
        return format_semver((major + 1, 0, 0))
    explicit = parse_semver(target)
    if explicit is None:
        raise ValueError("Target version %r must be patch, minor, major, or MAJOR.MINOR.PATCH" % target)
    if explicit <= current:
        raise ValueError("Target version %s must be greater than current version %s" % (target, current_str))
    return format_semver(explicit)


def parse_iso_date(text):
    """Parse strict YYYY-MM-DD as a real calendar date, or return None."""
    if not isinstance(text, str) or not ISO_DATE_RE.match(text):
        return None
    try:
        return datetime.date.fromisoformat(text)
    except ValueError:
        return None


def _check_text_style(line_number, line, errors):
    if EM_OR_EN_DASH_RE.search(line):
        errors.append("CHANGELOG.md:%d contains an em dash or en dash; use a plain hyphen or punctuation instead" % line_number)
    if SPACED_DOUBLE_HYPHEN_RE.search(line):
        errors.append("CHANGELOG.md:%d contains '--' used as a dash; rewrite with plain punctuation" % line_number)
    if EMOJI_RE.search(line):
        errors.append("CHANGELOG.md:%d contains an emoji; emojis are not allowed" % line_number)
    placeholder = PLACEHOLDER_RE.search(line)
    if placeholder:
        errors.append("CHANGELOG.md:%d contains placeholder text %r" % (line_number, placeholder.group(0)))
    jargon = INTERNAL_JARGON_RE.search(line)
    if jargon:
        errors.append("CHANGELOG.md:%d uses internal engineering jargon %r; rewrite in plain user-facing language" % (line_number, jargon.group(0)))
    cliche = AI_CLICHE_RE.search(line)
    if cliche:
        errors.append("CHANGELOG.md:%d uses cliche wording %r; use plain direct wording" % (line_number, cliche.group(0)))


def parse_changelog(text):
    """Parse CHANGELOG.md into (sections, errors)."""
    errors = []
    sections = []
    if not text or not text.strip():
        return sections, ["CHANGELOG.md is empty"]
    if not text.endswith("\n"):
        errors.append("CHANGELOG.md must end with a trailing newline")

    lines = text.splitlines()
    first_non_blank = None
    for idx, line in enumerate(lines, 1):
        if line.strip():
            first_non_blank = idx
            break
    if first_non_blank is None or lines[first_non_blank - 1] != "# Changelog":
        errors.append("CHANGELOG.md must begin with '# Changelog'")
        return sections, errors

    for line_no, line in enumerate(lines, 1):
        _check_text_style(line_no, line, errors)

    block_starts = []
    for line_no in range(first_non_blank + 1, len(lines) + 1):
        line = lines[line_no - 1]
        if line.startswith("# "):
            errors.append("CHANGELOG.md:%d unexpected top-level heading %r" % (line_no, line))
        elif line.startswith("####"):
            errors.append("CHANGELOG.md:%d headings deeper than '###' are not allowed (%r)" % (line_no, line))
        elif line.startswith("## "):
            block_starts.append(line_no)

    if not block_starts:
        errors.append("CHANGELOG.md has no version sections ('## [X.Y.Z] - YYYY-MM-DD - Title')")
        return sections, errors

    for line_no in range(first_non_blank + 1, block_starts[0]):
        stripped = lines[line_no - 1].strip()
        if stripped.startswith("### ") or stripped.startswith("- "):
            errors.append("CHANGELOG.md:%d content before the first version heading must be plain intro text only" % line_no)

    for index, start_line in enumerate(block_starts):
        end_line = block_starts[index + 1] - 1 if index + 1 < len(block_starts) else len(lines)
        heading = lines[start_line - 1]
        match = HEADING_RE.match(heading)
        if not match:
            errors.append(
                "CHANGELOG.md:%d invalid version heading %r; expected '## [X.Y.Z] - YYYY-MM-DD - Short Title'"
                % (start_line, heading)
            )
            continue

        version = "%s.%s.%s" % (match.group(1), match.group(2), match.group(3))
        semver = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
        date_str = match.group(4)
        title = match.group(5).strip()
        date_value = parse_iso_date(date_str)
        if date_value is None:
            errors.append("CHANGELOG.md:%d invalid calendar date %r" % (start_line, date_str))
        if not title:
            errors.append("CHANGELOG.md:%d release title must not be empty" % start_line)

        body_lines = lines[start_line:end_line]
        section = ReleaseSection(version, semver, date_str, date_value, title, start_line, body_lines)
        sections.append(section)

        seen_subsections = []
        current_subsection = None
        current_subsection_line = None
        current_bullets = 0
        summary_lines = []

        for offset, line in enumerate(body_lines, start=start_line + 1):
            stripped = line.strip()
            if line.startswith("### "):
                if current_subsection is not None and current_bullets == 0:
                    errors.append(
                        "CHANGELOG.md:%d subsection '### %s' has no bullet items"
                        % (current_subsection_line, current_subsection)
                    )
                sub_name = line[4:].strip()
                if sub_name not in SUBSECTION_ORDER:
                    errors.append(
                        "CHANGELOG.md:%d unknown subsection %r; allowed subsections are %s"
                        % (offset, sub_name, ", ".join(SUBSECTIONS))
                    )
                    current_subsection = None
                    current_subsection_line = None
                    current_bullets = 0
                    continue
                if sub_name in seen_subsections:
                    errors.append("CHANGELOG.md:%d duplicate subsection '### %s' in [%s]" % (offset, sub_name, version))
                elif seen_subsections and SUBSECTION_ORDER[sub_name] < SUBSECTION_ORDER[seen_subsections[-1]]:
                    errors.append(
                        "CHANGELOG.md:%d subsection '### %s' is out of order (use %s)"
                        % (offset, sub_name, " -> ".join(SUBSECTIONS))
                    )
                seen_subsections.append(sub_name)
                current_subsection = sub_name
                current_subsection_line = offset
                current_bullets = 0
            elif current_subsection is None:
                if not stripped:
                    continue
                if stripped.startswith(("- ", "* ")):
                    errors.append(
                        "CHANGELOG.md:%d bullet item appears before a subsection heading (### Added / Updated / Fixed / Removed)"
                        % offset
                    )
                else:
                    summary_lines.append(stripped)
            else:
                if not stripped:
                    continue
                if line.startswith("- "):
                    bullet_body = line[2:].strip()
                    if not bullet_body:
                        errors.append("CHANGELOG.md:%d empty bullet item" % offset)
                    elif re.match(r"\A\*\*[^*]+:\*\*\s*\Z", bullet_body):
                        errors.append("CHANGELOG.md:%d bullet label has no description after it" % offset)
                    current_bullets += 1
                elif line.startswith("  ") and current_bullets > 0:
                    continue
                else:
                    errors.append(
                        "CHANGELOG.md:%d expected a '- ' bullet item under '### %s'"
                        % (offset, current_subsection)
                    )

        if current_subsection is not None and current_bullets == 0:
            errors.append(
                "CHANGELOG.md:%d subsection '### %s' has no bullet items"
                % (current_subsection_line, current_subsection)
            )
        if not summary_lines:
            errors.append("CHANGELOG.md:%d release [%s] is missing its plain-English summary paragraph" % (start_line, version))
        if not seen_subsections:
            errors.append(
                "CHANGELOG.md:%d release [%s] must include at least one subsection (### Added, ### Updated, ### Fixed, or ### Removed)"
                % (start_line, version)
            )

    return sections, errors


def parse_section_details(section):
    """Extract `(summary_text, subsections)` from a `ReleaseSection`."""
    summary_paragraphs = []
    current_para = []
    subsections = []
    current_name = None
    current_bullets = None

    for line in section.raw_lines:
        stripped = line.strip()
        if line.startswith("### "):
            if current_para:
                summary_paragraphs.append(" ".join(current_para))
                current_para = []
            if current_name is not None and current_bullets:
                subsections.append((current_name, current_bullets))
            current_name = line[4:].strip()
            current_bullets = []
        elif current_name is None:
            if not stripped:
                if current_para:
                    summary_paragraphs.append(" ".join(current_para))
                    current_para = []
            else:
                current_para.append(stripped)
        else:
            if not stripped:
                continue
            if line.startswith("- "):
                current_bullets.append(line[2:].strip())
            elif line.startswith("  ") and current_bullets:
                current_bullets[-1] = current_bullets[-1] + " " + stripped

    if current_para:
        summary_paragraphs.append(" ".join(current_para))
    if current_name is not None and current_bullets:
        subsections.append((current_name, current_bullets))

    return "\n\n".join(summary_paragraphs).strip(), subsections


def _normalize_bullet_key(text):
    return re.sub(r"\s+", " ", (text or "").strip())


def diff_changelog_bullets(previous_text, current_text):
    """Return newly added changelog bullets between `previous_text` and `current_text`."""
    if not current_text:
        return []
    curr_sections, _ = parse_changelog(current_text)
    if not curr_sections:
        return []

    prev_sections = []
    if previous_text:
        prev_sections, _ = parse_changelog(previous_text)

    known_bullets = set()
    for section in prev_sections:
        _, subsections = parse_section_details(section)
        for _, bullets in subsections:
            for bullet in bullets:
                known_bullets.add(_normalize_bullet_key(bullet))

    if prev_sections:
        floor_semver = prev_sections[0].semver
        candidate_sections = [s for s in curr_sections if s.semver >= floor_semver]
    else:
        candidate_sections = [curr_sections[0]]

    grouped = {name: [] for name in SUBSECTIONS}
    seen_new = set()
    for section in candidate_sections:
        _, subsections = parse_section_details(section)
        for name, bullets in subsections:
            bucket = grouped.setdefault(name, [])
            for bullet in bullets:
                key = _normalize_bullet_key(bullet)
                if key and key not in known_bullets and key not in seen_new:
                    seen_new.add(key)
                    bucket.append(bullet)

    ordered = []
    for name in SUBSECTIONS:
        if grouped.get(name):
            ordered.append((name, grouped[name]))
    for name, bullets in grouped.items():
        if name not in SUBSECTION_ORDER and bullets:
            ordered.append((name, bullets))
    return ordered


def diff_top_section_bullets(previous_text, current_text):
    """Return bullets in the top section of `current_text` not already in `previous_text`."""
    if not current_text:
        return []
    curr_sections, _ = parse_changelog(current_text)
    if not curr_sections:
        return []

    known_bullets = set()
    if previous_text:
        prev_sections, _ = parse_changelog(previous_text)
        for section in prev_sections:
            _, subsections = parse_section_details(section)
            for _, bullets in subsections:
                for bullet in bullets:
                    known_bullets.add(_normalize_bullet_key(bullet))

    added = []
    seen_new = set()
    _, subsections = parse_section_details(curr_sections[0])
    for _, bullets in subsections:
        for bullet in bullets:
            key = _normalize_bullet_key(bullet)
            if key and key not in known_bullets and key not in seen_new:
                seen_new.add(key)
                added.append(bullet)
    return added


def validate(
    version_text,
    changelog_text,
    base_version_text=None,
    base_changelog_text=None,
    require_bump=False,
    main_version_text=None,
    require_entry=False,
    main_changelog_text=None,
):
    """Validate VERSION and CHANGELOG.md, optionally against a base branch and main."""
    errors = []
    version, semver, version_error = parse_version_file(version_text)
    if version_error:
        errors.append(version_error)

    sections, parse_errors = parse_changelog(changelog_text or "")
    errors.extend(parse_errors)

    if sections:
        if version is not None and sections[0].version != version:
            errors.append(
                "VERSION (%s) does not match top CHANGELOG.md heading [%s] (line %d)"
                % (version, sections[0].version, sections[0].line)
            )

        seen_versions = set()
        for idx, section in enumerate(sections):
            if section.version in seen_versions:
                errors.append("CHANGELOG.md:%d duplicate version [%s]" % (section.line, section.version))
            seen_versions.add(section.version)
            if idx > 0:
                prev = sections[idx - 1]
                if section.semver >= prev.semver:
                    errors.append(
                        "CHANGELOG.md:%d version [%s] must be strictly lower than [%s] above it"
                        % (section.line, section.version, prev.version)
                    )
                if prev.date_value is not None and section.date_value is not None:
                    if section.date_value > prev.date_value:
                        errors.append(
                            "CHANGELOG.md:%d date %s is newer than [%s]'s date %s above it"
                            % (section.line, section.date_str, prev.version, prev.date_str)
                        )

    main_version = None
    main_semver = None
    if main_version_text is not None:
        main_version, main_semver, main_error = parse_version_file(main_version_text)
        if main_error:
            errors.append("Main ref VERSION is invalid: %s" % main_error)

    base_version = None
    base_semver = None
    if base_version_text is not None:
        base_version, base_semver, base_error = parse_version_file(base_version_text)
        if base_error:
            errors.append("Base ref VERSION is invalid: %s" % base_error)
        elif base_semver is not None and semver is not None:
            if semver < base_semver:
                errors.append(
                    "VERSION (%s) is lower than base VERSION (%s); versions may only move forward"
                    % (version, base_version)
                )
            elif require_bump and semver == base_semver:
                errors.append(
                    "VERSION (%s) matches base VERSION (%s); bump VERSION and add a release entry in CHANGELOG.md on development before merging to main"
                    % (version, base_version)
                )

    strict_pr = require_entry or require_bump
    if strict_pr:
        if base_version_text is not None and base_changelog_text is None:
            errors.append("Base ref CHANGELOG.md is missing while base VERSION exists")
        if base_changelog_text is not None and base_version_text is None:
            errors.append("Base ref VERSION is missing while base CHANGELOG.md exists")
        if main_version_text is not None and main_changelog_text is None:
            errors.append("Main ref CHANGELOG.md is missing while main VERSION exists")
        if main_changelog_text is not None and main_version_text is None:
            errors.append("Main ref VERSION is missing while main CHANGELOG.md exists")

    effective_main_version = main_version
    effective_main_semver = main_semver
    if effective_main_semver is None and require_bump and base_semver is not None:
        effective_main_version = base_version
        effective_main_semver = base_semver

    effective_main_changelog = main_changelog_text
    if effective_main_changelog is None and require_bump and base_changelog_text is not None:
        effective_main_changelog = base_changelog_text

    main_sections = None
    main_version_set = None
    if effective_main_changelog is not None:
        parsed_main_sections, main_parse_errors = parse_changelog(effective_main_changelog)
        if main_parse_errors:
            if strict_pr:
                errors.append("Main ref CHANGELOG.md is invalid: %s" % main_parse_errors[0])
        else:
            main_sections = parsed_main_sections
            main_version_set = {
                section.version
                for section in main_sections
                if effective_main_semver is None or section.semver <= effective_main_semver
            }

    if base_changelog_text is not None and sections:
        base_sections, _ = parse_changelog(base_changelog_text)
        current_versions = {section.version for section in sections}
        base_versions = {section.version for section in base_sections}

        promotable_top = None
        if not require_bump and base_sections:
            top_base = base_sections[0]
            top_is_unreleased = effective_main_semver is None or top_base.semver > effective_main_semver
            if top_is_unreleased and sections[0].semver > top_base.semver:
                promotable_top = top_base.version

        dropped = []
        for section in base_sections:
            if section.version in current_versions or section.version == promotable_top:
                continue
            if (
                not require_bump
                and effective_main_semver is not None
                and section.semver > effective_main_semver
                and base_sections
                and sections[0].semver >= base_sections[0].semver
            ):
                continue
            if (
                not require_bump
                and main_version_set is not None
                and section.version not in main_version_set
            ):
                continue
            dropped.append(section.version)
        if dropped:
            errors.append(
                "CHANGELOG.md removed previously recorded version(s): %s" % ", ".join(dropped)
            )
        if require_bump and sections[0].version in base_versions:
            errors.append(
                "Top CHANGELOG.md version [%s] already exists on base branch; add a new bumped release entry before merging to main"
                % sections[0].version
            )

    if effective_main_semver is not None and sections:
        unreleased = [section for section in sections if section.semver > effective_main_semver]
        if len(unreleased) > 1:
            errors.append(
                "CHANGELOG.md has multiple unreleased sections above main (%s): %s; "
                "promote the existing unreleased section in place to [%s] instead of keeping multiple unreleased headings"
                % (
                    effective_main_version,
                    ", ".join(section.version for section in unreleased),
                    sections[0].version,
                )
            )

    not_behind_main = (
        semver is None or effective_main_semver is None or semver >= effective_main_semver
    )
    if strict_pr and not_behind_main and main_sections is not None and sections:
        current_by_version = {section.version: section for section in sections}
        shipped_by_version = {}
        for shipped in main_sections:
            if effective_main_semver is not None and shipped.semver > effective_main_semver:
                continue
            shipped_by_version[shipped.version] = shipped
            current = current_by_version.get(shipped.version)
            if current is None:
                errors.append(
                    "CHANGELOG.md is missing already-shipped release [%s] from main"
                    % shipped.version
                )
            elif (
                current.date_str != shipped.date_str
                or current.title != shipped.title
                or current.body != shipped.body
            ):
                if effective_main_semver is not None and sections[0].semver <= effective_main_semver:
                    if version is not None and semver is not None and semver > effective_main_semver:
                        target_hint = "record new updates under a new [%s] section" % version
                    else:
                        target_hint = "open a new bumped release section for new updates"
                else:
                    target_hint = "record new updates under [%s]" % sections[0].version
                errors.append(
                    "CHANGELOG.md modified already-shipped release [%s]; keep shipped release notes identical to main and %s"
                    % (shipped.version, target_hint)
                )

        if effective_main_semver is not None:
            for section in sections:
                if section.semver <= effective_main_semver and section.version not in shipped_by_version:
                    errors.append(
                        "CHANGELOG.md includes unshipped historical release [%s] not present on main"
                        % section.version
                    )

    if require_entry:
        version_blocked_by_main = False
        if main_semver is not None and semver is not None:
            if semver < main_semver:
                version_blocked_by_main = True
                errors.append(
                    "VERSION (%s) is behind main (%s); merge or rebase on current development before updating CHANGELOG.md"
                    % (version, main_version)
                )
            elif semver == main_semver:
                version_blocked_by_main = True
                errors.append(
                    "VERSION (%s) still matches main (%s); bump VERSION to %s (patch) or %s (minor) and open the new section in CHANGELOG.md (docs/CHANGELOG.md)"
                    % (
                        version,
                        main_version,
                        bump_semver(version, "patch"),
                        bump_semver(version, "minor"),
                    )
                )
        if (
            not version_blocked_by_main
            and base_changelog_text is not None
            and sections
            and version is not None
            and sections[0].version == version
        ):
            if not diff_top_section_bullets(base_changelog_text, changelog_text):
                errors.append(
                    "CHANGELOG.md must add or update at least one bullet in [%s] for every pull request into development (docs/CHANGELOG.md)"
                    % sections[0].version
                )

    return errors


TOML_VERSION_ASSIGN_RE = re.compile(r'^(\s*version\s*=\s*")([^"]*)(".*)$')
TOML_WORKSPACE_VERSION_RE = re.compile(r"^\s*version\.workspace\s*=\s*true\s*$")
TOML_INLINE_WORKSPACE_VERSION_RE = re.compile(
    r"^\s*version\s*=\s*\{[^}]*\bworkspace\s*=\s*true\b[^}]*\}\s*$"
)
TOML_NAME_ASSIGN_RE = re.compile(r'^\s*name\s*=\s*"([^"]+)"\s*$')
TOML_SOURCE_ASSIGN_RE = re.compile(r"^\s*source\s*=")


def _strip_toml_comment(line):
    """Strip a trailing TOML # comment while ignoring # inside quoted strings."""
    in_double = False
    in_single = False
    escaped = False
    for idx, ch in enumerate(line):
        if in_double:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
            elif ch == "'":
                in_single = True
            elif ch == "#":
                return line[:idx]
    return line


def _resolve_cargo_toml_path(version_file, cargo_toml_arg):
    """Return (cargo_toml_path_or_None, was_explicit)."""
    if cargo_toml_arg == "":
        return None, False
    if cargo_toml_arg is not None:
        return cargo_toml_arg, True
    version_dir = os.path.dirname(version_file) or "."
    candidate = os.path.join(version_dir, "Cargo.toml")
    if os.path.exists(candidate):
        return candidate, False
    return None, False


def parse_workspace_cargo_version(cargo_toml_text):
    """Extract [workspace.package] version from root Cargo.toml."""
    if cargo_toml_text is None:
        return None, "Cargo.toml is missing"
    in_section = False
    for line in cargo_toml_text.splitlines():
        stripped = _strip_toml_comment(line).strip()
        if not stripped:
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            in_section = stripped == "[workspace.package]"
            continue
        if in_section:
            match = TOML_VERSION_ASSIGN_RE.match(stripped)
            if match:
                raw = match.group(2).strip()
                if parse_semver(raw) is None:
                    return None, "Cargo.toml [workspace.package] version %r is not strict MAJOR.MINOR.PATCH" % raw
                return raw, None
    return None, "Cargo.toml is missing [workspace.package] version"


def update_workspace_cargo_version(cargo_toml_text, new_version):
    """Update [workspace.package] version in Cargo.toml, preserving formatting."""
    if parse_semver(new_version) is None:
        raise ValueError("Invalid Cargo workspace version %r" % new_version)
    in_section = False
    updated = []
    replaced = False
    for line in cargo_toml_text.splitlines(keepends=True):
        ending = ""
        body = line
        if body.endswith("\r\n"):
            ending = "\r\n"
            body = body[:-2]
        elif body.endswith("\n"):
            ending = "\n"
            body = body[:-1]
        code = _strip_toml_comment(body)
        comment = body[len(code) :]
        stripped = code.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_section = stripped == "[workspace.package]"
            updated.append(line)
            continue
        if in_section and not replaced:
            match = TOML_VERSION_ASSIGN_RE.match(code)
            if match:
                updated.append(match.group(1) + new_version + match.group(3) + comment + ending)
                replaced = True
                continue
        updated.append(line)
    if not replaced:
        raise ValueError("Cargo.toml is missing [workspace.package] version")
    return "".join(updated)


def parse_workspace_members(cargo_toml_text):
    """Return the list of relative member directories under [workspace].members."""
    if cargo_toml_text is None:
        return []
    in_workspace = False
    collecting = False
    buffer = []
    for line in cargo_toml_text.splitlines():
        stripped = _strip_toml_comment(line).strip()
        if not stripped:
            continue
        if not collecting and stripped.startswith("[") and stripped.endswith("]"):
            in_workspace = stripped == "[workspace]"
            continue
        if not in_workspace:
            continue
        if not collecting:
            match = re.match(r"^members\s*=\s*\[(.*)$", stripped)
            if match:
                rest = match.group(1)
                if "]" in rest:
                    buffer.append(rest.split("]", 1)[0])
                    break
                buffer.append(rest)
                collecting = True
        else:
            if "]" in stripped:
                buffer.append(stripped.split("]", 1)[0])
                break
            buffer.append(stripped)
    return re.findall(r'"([^"]+)"', "\n".join(buffer))


def parse_member_cargo_package(member_toml_text):
    """Parse [package] name and version (workspace inheritance or literal) from a crate Cargo.toml."""
    in_package = False
    name = None
    uses_workspace = False
    literal_version = None
    for line in (member_toml_text or "").splitlines():
        stripped = _strip_toml_comment(line).strip()
        if not stripped:
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            in_package = stripped == "[package]"
            continue
        if not in_package:
            continue
        if name is None:
            name_match = TOML_NAME_ASSIGN_RE.match(stripped)
            if name_match:
                name = name_match.group(1)
                continue
        if TOML_WORKSPACE_VERSION_RE.match(stripped) or TOML_INLINE_WORKSPACE_VERSION_RE.match(stripped):
            uses_workspace = True
            continue
        ver_match = TOML_VERSION_ASSIGN_RE.match(stripped)
        if ver_match:
            literal_version = ver_match.group(2).strip()
    return name, uses_workspace, literal_version


def _iter_cargo_lock_blocks(lock_text):
    """Split Cargo.lock lines into chunks preserving exact line endings."""
    lines = lock_text.splitlines(keepends=True)
    blocks = []
    current = []
    for line in lines:
        stripped = _strip_toml_comment(line).strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            if current:
                blocks.append(current)
            current = [line]
        else:
            current.append(line)
    if current:
        blocks.append(current)
    return blocks


def _cargo_lock_block_package_info(block):
    """If block is a local workspace [[package]] (no source = ...), return (name, version, ver_idx)."""
    if not block:
        return None
    header = _strip_toml_comment(block[0]).strip()
    if header != "[[package]]":
        return None
    name = None
    version = None
    ver_idx = None
    for idx in range(1, len(block)):
        stripped = _strip_toml_comment(block[idx]).strip()
        if not stripped:
            continue
        if TOML_SOURCE_ASSIGN_RE.match(stripped):
            return None
        if name is None:
            name_match = TOML_NAME_ASSIGN_RE.match(stripped)
            if name_match:
                name = name_match.group(1)
                continue
        if ver_idx is None:
            ver_match = TOML_VERSION_ASSIGN_RE.match(stripped)
            if ver_match:
                version = ver_match.group(2).strip()
                ver_idx = idx
    if name is None or ver_idx is None:
        return None
    return name, version, ver_idx


def validate_cargo_lock_versions(lock_text, member_names, expected_version):
    """Verify every workspace member package in Cargo.lock matches expected_version."""
    if not member_names or lock_text is None:
        return []
    wanted = set(member_names)
    found = {}
    errors = []
    for block in _iter_cargo_lock_blocks(lock_text):
        info = _cargo_lock_block_package_info(block)
        if info is None:
            continue
        name, version, _ = info
        if name in wanted:
            found[name] = version
            if version != expected_version:
                errors.append(
                    "Cargo.lock package %r has version %s, expected %s to match VERSION"
                    % (name, version, expected_version)
                )
    missing = sorted(wanted - set(found.keys()))
    if missing:
        errors.append(
            "Cargo.lock is missing workspace package(s): %s" % ", ".join(missing)
        )
    return errors


def update_cargo_lock_versions(lock_text, member_names, new_version):
    """Update workspace member package versions in Cargo.lock, preserving formatting."""
    if parse_semver(new_version) is None:
        raise ValueError("Invalid Cargo.lock version %r" % new_version)
    wanted = set(member_names)
    out = []
    for block in _iter_cargo_lock_blocks(lock_text):
        info = _cargo_lock_block_package_info(block)
        if info is not None and info[0] in wanted:
            ver_idx = info[2]
            line = block[ver_idx]
            ending = ""
            body = line
            if body.endswith("\r\n"):
                ending = "\r\n"
                body = body[:-2]
            elif body.endswith("\n"):
                ending = "\n"
                body = body[:-1]
            code = _strip_toml_comment(body)
            comment = body[len(code) :]
            match = TOML_VERSION_ASSIGN_RE.match(code)
            if match:
                block = list(block)
                block[ver_idx] = match.group(1) + new_version + match.group(3) + comment + ending
        out.extend(block)
    return "".join(out)


def _collect_workspace_member_manifests(cargo_toml_path, cargo_toml_text):
    """Resolve member Cargo.toml paths safely within the workspace root."""
    workspace_root = os.path.realpath(os.path.dirname(os.path.abspath(cargo_toml_path)))
    members = []
    errors = []
    for rel in parse_workspace_members(cargo_toml_text):
        if os.path.isabs(rel) or ".." in rel.replace("\\", "/").split("/"):
            errors.append("Cargo.toml workspace member %r escapes workspace root" % rel)
            continue
        member_manifest = os.path.join(workspace_root, rel, "Cargo.toml")
        resolved = os.path.realpath(member_manifest)
        if resolved != workspace_root and not resolved.startswith(workspace_root + os.sep):
            errors.append("Cargo.toml workspace member %r resolves outside workspace root" % rel)
            continue
        members.append((rel, member_manifest))
    return members, errors


def validate_cargo_workspace_version(expected_version, cargo_toml_path):
    """Validate Cargo.toml [workspace.package] version, member crates, and Cargo.lock against VERSION."""
    cargo_text = read_file_optional(cargo_toml_path)
    if cargo_text is None:
        return ["Cargo.toml not found at %s" % cargo_toml_path]
    errors = []
    ws_version, ws_err = parse_workspace_cargo_version(cargo_text)
    if ws_err:
        errors.append(ws_err)
    elif ws_version != expected_version:
        errors.append(
            "Cargo.toml [workspace.package] version (%s) does not match VERSION (%s)"
            % (ws_version, expected_version)
        )

    members, member_path_errors = _collect_workspace_member_manifests(cargo_toml_path, cargo_text)
    errors.extend(member_path_errors)

    member_names = []
    for rel, member_manifest in members:
        member_text = read_file_optional(member_manifest)
        if member_text is None:
            errors.append("Workspace member manifest %s/Cargo.toml is missing" % rel)
            continue
        pkg_name, uses_workspace, literal_version = parse_member_cargo_package(member_text)
        if pkg_name:
            member_names.append(pkg_name)
        if not uses_workspace:
            if literal_version is None:
                errors.append(
                    "%s/Cargo.toml is missing `version.workspace = true`" % rel
                )
            elif literal_version != expected_version:
                errors.append(
                    "%s/Cargo.toml pins version %s instead of inheriting workspace version %s (`version.workspace = true`)"
                    % (rel, literal_version, expected_version)
                )

    lock_path = os.path.join(os.path.dirname(os.path.abspath(cargo_toml_path)), "Cargo.lock")
    lock_text = read_file_optional(lock_path)
    if lock_text is not None:
        errors.extend(validate_cargo_lock_versions(lock_text, member_names, expected_version))

    return errors


def _git_env():
    env = dict(os.environ)
    env["LC_ALL"] = "C"
    return env


def _is_safe_git_arg(value):
    return (
        isinstance(value, str)
        and bool(value)
        and not value.startswith("-")
        and "\x00" not in value
        and "\n" not in value
        and "\r" not in value
    )


def _require_safe_git_arg(value, label):
    if not _is_safe_git_arg(value):
        raise RuntimeError(
            "invalid %s %r (must be non-empty and must not start with '-')" % (label, value)
        )


def _git_ref_exists(ref, cwd="."):
    if not _is_safe_git_arg(ref):
        return False
    done = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", "--end-of-options", ref + "^{commit}"],
        cwd=cwd,
        env=_git_env(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return done.returncode == 0


def _git_repo_root(cwd="."):
    done = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        cwd=cwd,
        env=_git_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if done.returncode != 0:
        raise RuntimeError("git rev-parse --show-toplevel failed: %s" % done.stderr.strip())
    return done.stdout.strip()


def _is_inside_dir(target, root):
    rel = os.path.relpath(target, root)
    return rel != ".." and not rel.startswith(".." + os.sep) and not os.path.isabs(rel)


def _git_repo_relpath(path, cwd="."):
    """Resolve `path` to a POSIX path inside the git repo, blocking symlink escapes."""
    repo_root = os.path.realpath(_git_repo_root(cwd=cwd))
    base_dir = os.path.realpath(cwd)
    candidate = path if os.path.isabs(path) else os.path.join(base_dir, path)
    resolved_target = os.path.realpath(candidate)
    if not _is_inside_dir(resolved_target, repo_root):
        raise RuntimeError("path %r is outside git repository %r" % (path, repo_root))
    parent_real = os.path.realpath(os.path.dirname(candidate))
    logical_path = os.path.normpath(os.path.join(parent_real, os.path.basename(candidate)))
    if not _is_inside_dir(logical_path, repo_root):
        raise RuntimeError("path %r is outside git repository %r" % (path, repo_root))
    return os.path.relpath(logical_path, repo_root).replace(os.sep, "/")


MAX_SYMLINK_HOPS = 8


def _git_ls_tree_entry(ref, git_path, cwd="."):
    _require_safe_git_arg(ref, "git ref")
    done = subprocess.run(
        ["git", "ls-tree", "-z", "--full-tree", "--end-of-options", ref, "--", git_path],
        cwd=cwd,
        env=_git_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if done.returncode != 0:
        raise RuntimeError("git ls-tree %s -- %s failed: %s" % (ref, git_path, done.stderr.strip()))
    entries = [entry for entry in done.stdout.split("\0") if entry]
    for entry in entries:
        if "\t" not in entry:
            continue
        meta, entry_path = entry.split("\t", 1)
        if entry_path != git_path:
            continue
        parts = meta.split()
        if len(parts) == 3:
            return parts[0], parts[1], parts[2]
    return None


def _git_cat_file_blob(sha, ref, git_path, cwd="."):
    if not re.match(r"\A[0-9a-fA-F]{40,64}\Z", sha or ""):
        raise RuntimeError("invalid git blob sha %r (%s:%s)" % (sha, ref, git_path))
    done = subprocess.run(
        ["git", "cat-file", "blob", sha],
        cwd=cwd,
        env=_git_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if done.returncode == 0:
        return done.stdout
    raise RuntimeError("git cat-file blob %s (%s:%s) failed: %s" % (sha, ref, git_path, done.stderr.strip()))


def _resolve_git_tree_blob(ref, original_path, cwd="."):
    pending = [part for part in original_path.split("/") if part]
    resolved_parts = []
    symlink_hops = 0
    seen_states = set()

    while pending:
        part = pending.pop(0)
        if part == ".":
            continue
        if part == "..":
            if not resolved_parts:
                raise RuntimeError("git symlink %s:%s points outside repository" % (ref, original_path))
            resolved_parts.pop()
            continue

        candidate = "/".join(resolved_parts + [part])
        entry = _git_ls_tree_entry(ref, candidate, cwd=cwd)
        if entry is None:
            if symlink_hops == 0:
                return None, None
            raise RuntimeError(
                "git symlink %s:%s target %r does not exist" % (ref, original_path, candidate)
            )
        mode, obj_type, sha = entry
        if mode == "120000":
            state = (candidate, tuple(pending))
            if state in seen_states:
                raise RuntimeError("git symlink loop resolving %s:%s" % (ref, original_path))
            symlink_hops += 1
            if symlink_hops > MAX_SYMLINK_HOPS:
                raise RuntimeError(
                    "git symlink chain for %s:%s exceeds maximum depth (%d)"
                    % (ref, original_path, MAX_SYMLINK_HOPS)
                )
            seen_states.add(state)
            target = _git_cat_file_blob(sha, ref, candidate, cwd=cwd)
            if not target or target.startswith("/"):
                raise RuntimeError(
                    "git symlink %s:%s points outside repository (%r)" % (ref, original_path, target)
                )
            target_parts = [seg for seg in target.split("/") if seg]
            if target.endswith("/"):
                target_parts.append(".")
            if not target_parts:
                raise RuntimeError(
                    "git symlink %s:%s points outside repository (%r)" % (ref, original_path, target)
                )
            pending = target_parts + pending
            continue

        if pending:
            if obj_type != "tree":
                raise RuntimeError(
                    "git path %s:%s traverses non-directory %r (%s)"
                    % (ref, original_path, candidate, obj_type)
                )
            resolved_parts.append(part)
        else:
            if obj_type != "blob":
                raise RuntimeError("%s:%s is a %s, not a file" % (ref, candidate, obj_type))
            return sha, candidate

    if symlink_hops > 0:
        raise RuntimeError("git symlink %s:%s does not resolve to a file" % (ref, original_path))
    return None, None


def git_show_optional(ref, path, cwd="."):
    """Return file text at `ref:path`, or None if the path does not exist at `ref`."""
    if not _git_ref_exists(ref, cwd=cwd):
        raise RuntimeError("git ref %r could not be resolved" % ref)
    original_path = _git_repo_relpath(path, cwd=cwd)
    sha, resolved_path = _resolve_git_tree_blob(ref, original_path, cwd=cwd)
    if sha is None:
        return None
    return _git_cat_file_blob(sha, ref, resolved_path, cwd=cwd)


def _git_fetch_main_ref_result(remote, local_ref="refs/fluxd-ci/main", cwd=".", timeout=15):
    """Shallow-fetch `<remote>/main` into `local_ref`; returns `(ok, error_detail)`."""
    if not _is_safe_git_arg(remote) or any(ch.isspace() for ch in remote):
        return False, "invalid git remote %r (must not start with '-' or contain whitespace)" % (remote,)
    if not _is_safe_git_arg(local_ref) or any(ch.isspace() for ch in local_ref):
        return False, "invalid local git ref %r" % (local_ref,)
    try:
        done = subprocess.run(
            ["git", "fetch", "--no-tags", "--depth=1", "--", remote, "+refs/heads/main:%s" % local_ref],
            cwd=cwd,
            env=_git_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
        if done.returncode == 0:
            return True, ""
        detail = (done.stderr or done.stdout or "").strip()
        return False, detail or ("git fetch exited with status %d" % done.returncode)
    except (OSError, subprocess.SubprocessError) as error:
        return False, str(error)


def git_fetch_main_ref(remote, local_ref="refs/fluxd-ci/main", cwd=".", timeout=15):
    """Best-effort bounded shallow fetch of `<remote>/main` into `local_ref`."""
    ok, _ = _git_fetch_main_ref_result(remote, local_ref=local_ref, cwd=cwd, timeout=timeout)
    return ok


def git_changed_files(base_ref, head_ref="HEAD", cwd="."):
    if not _is_safe_git_arg(base_ref) or not _is_safe_git_arg(head_ref):
        return []
    done = subprocess.run(
        ["git", "diff", "--no-renames", "--name-only", "-z", "--end-of-options", base_ref, head_ref, "--"],
        cwd=cwd,
        env=_git_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if done.returncode != 0:
        return []
    return [p for p in done.stdout.decode("utf-8", "surrogateescape").split("\0") if p]


def read_file_optional(path):
    if not os.path.exists(path):
        return None
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def insert_new_section(changelog_text, new_version, date_str, title, summary=None):
    """Prepend a new release section right under `# Changelog`."""
    lines = changelog_text.splitlines()
    if not any(line.strip() == "# Changelog" for line in lines):
        lines = ["# Changelog", ""] + lines

    insert_at = None
    for idx, line in enumerate(lines):
        if line.startswith("## "):
            insert_at = idx
            break
    if insert_at is None:
        insert_at = len(lines)

    summary_line = (summary or ("Version %s TODO summarize what changed for node operators." % new_version)).strip()
    block = [
        "## [%s] - %s - %s" % (new_version, date_str, title.strip()),
        "",
        summary_line,
        "",
        "### Added",
        "",
        "- **Area:** TODO describe the change in plain language.",
        "",
    ]
    before = lines[:insert_at]
    while before and not before[-1].strip():
        before.pop()
    after = lines[insert_at:]
    result = before + [""] + block + after
    return "\n".join(result).rstrip("\n") + "\n"


def cmd_check(args):
    if args.require_bump and not args.base_ref:
        print("::error::--require-bump requires --base-ref")
        return 1
    if args.require_entry and not args.base_ref:
        print("::error::--require-entry requires --base-ref")
        return 1

    version_text = read_file_optional(args.version_file)
    changelog_text = read_file_optional(args.changelog_file)

    base_version_text = None
    base_changelog_text = None
    if args.base_ref:
        try:
            base_version_text = git_show_optional(args.base_ref, args.version_file)
            base_changelog_text = git_show_optional(args.base_ref, args.changelog_file)
        except RuntimeError as error:
            print("::error::%s" % error)
            return 1

    main_ref = args.notify_main_ref
    if not main_ref and args.fetch_main_remote:
        fetched, fetch_error = _git_fetch_main_ref_result(args.fetch_main_remote)
        if fetched:
            main_ref = "refs/fluxd-ci/main"
        elif args.require_entry:
            detail = (": %s" % fetch_error) if fetch_error else ""
            print("::error::could not fetch main from %r to verify VERSION against main%s" % (args.fetch_main_remote, detail))
            return 1

    main_version_text = None
    main_changelog_text = None
    if main_ref:
        if not _git_ref_exists(main_ref):
            if args.require_entry:
                print("::error::main ref %r could not be resolved" % main_ref)
                return 1
        else:
            try:
                main_version_text = git_show_optional(main_ref, args.version_file)
                main_changelog_text = git_show_optional(main_ref, args.changelog_file)
            except RuntimeError as error:
                if args.require_entry:
                    print("::error::%s" % error)
                    return 1
                main_version_text = None
                main_changelog_text = None

    errors = validate(
        version_text,
        changelog_text,
        base_version_text=base_version_text,
        base_changelog_text=base_changelog_text,
        require_bump=args.require_bump,
        main_version_text=main_version_text,
        require_entry=args.require_entry,
        main_changelog_text=main_changelog_text,
    )
    current_version, _, current_version_err = parse_version_file(version_text)
    cargo_toml_path, _ = _resolve_cargo_toml_path(
        args.version_file, getattr(args, "cargo_toml", None)
    )
    if cargo_toml_path is not None and current_version_err is None:
        errors.extend(validate_cargo_workspace_version(current_version, cargo_toml_path))
    if errors:
        for error in errors:
            print("::error::%s" % error)
        return 1

    if not args.require_entry and main_version_text is not None:
        current_ver, current_sem, _ = parse_version_file(version_text)
        main_ver, main_sem, _ = parse_version_file(main_version_text)
        if current_sem is not None and main_sem is not None:
            if current_sem < main_sem:
                print(
                    "::notice::VERSION (%s) is behind main (%s). Merge or rebase on current development before bumping."
                    % (current_ver, main_ver)
                )
            elif current_sem == main_sem:
                base_for_diff = args.base_ref or "HEAD^1"
                changed = git_changed_files(base_for_diff, "HEAD") if _git_ref_exists(base_for_diff) else []
                touches_product = any(path.startswith(PRODUCT_PATH_PREFIXES) for path in changed)
                if touches_product:
                    next_minor = bump_semver(current_ver, "minor")
                    next_patch = bump_semver(current_ver, "patch")
                    print(
                        "::notice::VERSION (%s) still matches main (%s). Bump VERSION to %s (feature) or %s (patch) "
                        "and open the new section in CHANGELOG.md (docs/CHANGELOG.md)."
                        % (current_ver, main_ver, next_minor, next_patch)
                    )

    version, _, _ = parse_version_file(version_text)
    sections, _ = parse_changelog(changelog_text)
    print("Changelog OK: version %s (%d release%s recorded)." % (version, len(sections), "" if len(sections) == 1 else "s"))
    return 0


def cmd_status(args):
    version_text = read_file_optional(args.version_file)
    version, semver, err = parse_version_file(version_text)
    if err:
        print("Error: %s" % err, file=sys.stderr)
        return 1

    main_version = None
    main_semver = None
    if _git_ref_exists(args.main_ref):
        try:
            main_text = git_show_optional(args.main_ref, args.version_file)
        except RuntimeError as error:
            print("Error: %s" % error, file=sys.stderr)
            return 1
        if main_text is not None:
            main_version, main_semver, _ = parse_version_file(main_text)

    print("Current VERSION: %s" % version)
    if main_version is None:
        print("Main (%s) VERSION: none (first release will establish %s on main)" % (args.main_ref, version))
        print("Status: ready to add entries under [%s]." % version)
    elif semver > main_semver:
        print("Main (%s) VERSION: %s" % (args.main_ref, main_version))
        print("Status: ahead of main. Add entries to [%s] in CHANGELOG.md (or bump patch -> minor if adding a feature)." % version)
    elif semver < main_semver:
        print("Main (%s) VERSION: %s" % (args.main_ref, main_version))
        print("Status: behind main. Merge or rebase on current development before bumping VERSION.")
        return 1
    else:
        print("Main (%s) VERSION: %s" % (args.main_ref, main_version))
        print(
            "Status: matches main. The next PR on development should bump VERSION "
            "to %s (patch) or %s (minor) and open that section in CHANGELOG.md."
            % (bump_semver(version, "patch"), bump_semver(version, "minor"))
        )
    return 0


def _first_section_heading(changelog_text):
    for idx, line in enumerate(changelog_text.splitlines()):
        if line.startswith("## "):
            match = HEADING_RE.match(line)
            version = "%s.%s.%s" % (match.group(1), match.group(2), match.group(3)) if match else None
            return idx, line, version
    return None, None, None


def promote_top_section(changelog_text, current_version, new_version, date_str, title, summary=None):
    """Promote the existing unreleased top section heading in place, keeping its bullets."""
    lines = changelog_text.splitlines()
    top_idx, heading_line, top_version = _first_section_heading(changelog_text)
    if top_idx is None:
        return insert_new_section(changelog_text, new_version, date_str, title, summary=summary)
    if top_version != current_version:
        raise ValueError(
            "top CHANGELOG.md heading %r does not match VERSION (%s)" % (heading_line, current_version)
        )

    next_idx = len(lines)
    for idx in range(top_idx + 1, len(lines)):
        if lines[idx].startswith("## "):
            next_idx = idx
            break

    new_heading = "## [%s] - %s - %s" % (new_version, date_str, title.strip())
    body = list(lines[top_idx + 1 : next_idx])
    first_sub = len(body)
    for idx, line in enumerate(body):
        if line.startswith("### "):
            first_sub = idx
            break

    if summary:
        new_body = ["", summary.strip(), ""] + body[first_sub:]
    else:
        prefix_old = "Version %s " % current_version
        prefix_new = "Version %s " % new_version
        updated_intro = []
        replaced = False
        for line in body[:first_sub]:
            if not replaced and line.startswith(prefix_old):
                updated_intro.append(prefix_new + line[len(prefix_old) :])
                replaced = True
            else:
                updated_intro.append(line)
        new_body = updated_intro + body[first_sub:]

    result = lines[:top_idx] + [new_heading] + new_body + lines[next_idx:]
    return "\n".join(result).rstrip("\n") + "\n"


def cmd_bump(args):
    version_text = read_file_optional(args.version_file)
    changelog_text = read_file_optional(args.changelog_file)
    current, current_semver, err = parse_version_file(version_text)
    if err:
        print("Error: %s" % err, file=sys.stderr)
        return 1
    if changelog_text is None:
        print("Error: %s does not exist" % args.changelog_file, file=sys.stderr)
        return 1

    date_str = args.date or datetime.date.today().isoformat()
    if parse_iso_date(date_str) is None:
        print("Error: invalid date %r (expected YYYY-MM-DD)" % date_str, file=sys.stderr)
        return 1
    if not args.title.strip():
        print("Error: --title must not be empty", file=sys.stderr)
        return 1
    if EM_OR_EN_DASH_RE.search(args.title):
        print("Error: --title must not contain em dashes or en dashes", file=sys.stderr)
        return 1

    try:
        next_version = bump_semver(current, args.target)
    except ValueError as error:
        print("Error: %s" % error, file=sys.stderr)
        return 1

    explicit_main_ref = getattr(args, "main_ref", None)
    if explicit_main_ref is not None and not explicit_main_ref.strip():
        print("Error: --main-ref must not be empty", file=sys.stderr)
        return 1
    main_ref = explicit_main_ref.strip() if explicit_main_ref is not None else "origin/main"
    main_version = None
    main_semver = None
    if main_ref:
        if explicit_main_ref is not None:
            if not _git_ref_exists(main_ref):
                print("Error: main ref %r could not be resolved" % main_ref, file=sys.stderr)
                return 1
            try:
                main_text = git_show_optional(main_ref, args.version_file)
            except RuntimeError as error:
                print("Error: %s" % error, file=sys.stderr)
                return 1
        else:
            main_text = None
            if _git_ref_exists(main_ref):
                try:
                    _git_repo_relpath(args.version_file)
                except RuntimeError:
                    main_text = None
                else:
                    try:
                        main_text = git_show_optional(main_ref, args.version_file)
                    except RuntimeError as error:
                        print("Error: %s" % error, file=sys.stderr)
                        return 1
        if main_text is not None:
            main_version, main_semver, main_err = parse_version_file(main_text)
            if main_err:
                print("Error: %s VERSION is invalid: %s" % (main_ref, main_err), file=sys.stderr)
                return 1

    if main_semver is not None and current_semver < main_semver:
        print(
            "Error: VERSION (%s) is behind %s (%s). Merge or rebase on current development before bumping."
            % (current, main_ref, main_version),
            file=sys.stderr,
        )
        return 1

    promoted_in_place = False
    if main_semver is not None and current_semver > main_semver:
        top_idx, heading_line, top_version = _first_section_heading(changelog_text)
        if top_idx is not None:
            if top_version != current:
                print(
                    "Error: top CHANGELOG.md heading %r does not match VERSION (%s); fix the heading before promoting to %s."
                    % (heading_line, current, next_version),
                    file=sys.stderr,
                )
                return 1
            promoted_in_place = True

    if promoted_in_place:
        updated_changelog = promote_top_section(
            changelog_text, current, next_version, date_str, args.title, summary=args.summary
        )
    else:
        updated_changelog = insert_new_section(
            changelog_text, next_version, date_str, args.title, summary=args.summary
        )

    cargo_toml_path, _ = _resolve_cargo_toml_path(
        args.version_file, getattr(args, "cargo_toml", None)
    )
    updated_cargo_toml = None
    lock_path = None
    updated_cargo_lock = None
    if cargo_toml_path is not None:
        cargo_text = read_file_optional(cargo_toml_path)
        if cargo_text is None:
            print("Error: %s does not exist" % cargo_toml_path, file=sys.stderr)
            return 1
        try:
            updated_cargo_toml = update_workspace_cargo_version(cargo_text, next_version)
        except ValueError as error:
            print("Error: %s" % error, file=sys.stderr)
            return 1
        members, member_errors = _collect_workspace_member_manifests(cargo_toml_path, cargo_text)
        if member_errors:
            for error in member_errors:
                print("Error: %s" % error, file=sys.stderr)
            return 1
        member_names = []
        for _, member_manifest in members:
            member_text = read_file_optional(member_manifest)
            if member_text is not None:
                pkg_name, _, _ = parse_member_cargo_package(member_text)
                if pkg_name:
                    member_names.append(pkg_name)
        candidate_lock = os.path.join(os.path.dirname(os.path.abspath(cargo_toml_path)), "Cargo.lock")
        lock_text = read_file_optional(candidate_lock)
        if lock_text is not None and member_names:
            lock_path = candidate_lock
            updated_cargo_lock = update_cargo_lock_versions(lock_text, member_names, next_version)

    with open(args.version_file, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(next_version + "\n")
    with open(args.changelog_file, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(updated_changelog)
    if cargo_toml_path is not None and updated_cargo_toml is not None:
        with open(cargo_toml_path, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(updated_cargo_toml)
    if lock_path is not None and updated_cargo_lock is not None:
        with open(lock_path, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(updated_cargo_lock)
    if promoted_in_place:
        print(
            "Promoted unreleased %s -> %s in place (%s - %s). Update %s with your new bullets and run "
            "`python3 tools/changelog/changelog.py check --base-ref origin/development --notify-main-ref origin/main --require-entry`."
            % (current, next_version, date_str, args.title.strip(), args.changelog_file)
        )
    else:
        print(
            "Bumped %s -> %s (%s - %s). Edit %s and run "
            "`python3 tools/changelog/changelog.py check --base-ref origin/development --notify-main-ref origin/main --require-entry`."
            % (current, next_version, date_str, args.title.strip(), args.changelog_file)
        )
    return 0


def cmd_extract(args):
    version_text = read_file_optional(args.version_file)
    changelog_text = read_file_optional(args.changelog_file)
    errors = validate(version_text, changelog_text)
    if errors:
        for error in errors:
            print("Error: %s" % error, file=sys.stderr)
        return 1

    sections, _ = parse_changelog(changelog_text)
    wanted = args.version
    if not wanted:
        wanted, _, _ = parse_version_file(version_text)

    for section in sections:
        if section.version == wanted:
            if args.format == "json":
                print(json.dumps({
                    "version": section.version,
                    "tag": section.tag,
                    "date": section.date_str,
                    "title": section.title,
                    "release_name": section.release_name,
                    "body": section.body,
                }, indent=2))
            else:
                print(section.body)
            return 0
    print("Error: version %s not found in %s" % (wanted, args.changelog_file), file=sys.stderr)
    return 1


def cmd_unreleased_prs(args):
    if not _git_ref_exists(args.base):
        print("Error: base ref %r could not be resolved" % args.base, file=sys.stderr)
        return 1
    output = subprocess.check_output(
        ["git", "log", "--first-parent", "--format=%h %cs %s", "--end-of-options", "%s..HEAD" % args.base, "--"],
        env=_git_env(),
        text=True,
        encoding="utf-8",
        errors="replace",
    ).strip()
    if not output:
        print("No commits ahead of %s." % args.base)
    else:
        print(output)
    return 0


def build_parser():
    parser = argparse.ArgumentParser(description="Validate, bump, and extract fluxd-rust changelog entries.")
    parser.add_argument("--version-file", default="VERSION", help="Path to VERSION file")
    parser.add_argument("--changelog-file", default="CHANGELOG.md", help="Path to CHANGELOG.md file")
    parser.add_argument(
        "--cargo-toml",
        default=None,
        help="Path to workspace Cargo.toml to validate and sync (defaults to Cargo.toml next to VERSION when present; pass '' to disable)",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    check = subparsers.add_parser("check", help="Validate VERSION and CHANGELOG.md")
    check.add_argument("--base-ref", default="", help="Git ref of the pull request base branch (e.g. HEAD^1)")
    check.add_argument("--require-bump", action="store_true", help="Require VERSION to be strictly greater than --base-ref")
    check.add_argument(
        "--require-entry",
        action="store_true",
        help="Require a new or updated bullet in the top CHANGELOG.md section vs --base-ref (and VERSION > main when known)",
    )
    check.add_argument("--notify-main-ref", default="", help="Local git ref of main for shipped-version checks and advisory bump notices")
    check.add_argument("--fetch-main-remote", default="", help="Shallow fetch remote (e.g. origin) to populate refs/fluxd-ci/main")
    check.set_defaults(func=cmd_check)

    status = subparsers.add_parser("status", help="Show whether development is ahead of main or needs a version bump")
    status.add_argument("--main-ref", default="origin/main", help="Git ref representing main")
    status.set_defaults(func=cmd_status)

    bump = subparsers.add_parser("bump", help="Bump VERSION and open or promote the unreleased section in CHANGELOG.md")
    bump.add_argument("target", help="patch, minor, major, or explicit MAJOR.MINOR.PATCH")
    bump.add_argument("--title", required=True, help="Short 2-6 word release title")
    bump.add_argument("--date", default="", help="Release date YYYY-MM-DD (defaults to today)")
    bump.add_argument("--summary", default="", help="Plain-English summary sentence for the release")
    bump.add_argument(
        "--main-ref",
        default=None,
        help="Git ref representing main (defaults to origin/main when present; promotes in place when ahead of main)",
    )
    bump.set_defaults(func=cmd_bump)

    extract = subparsers.add_parser("extract", help="Extract one release section from CHANGELOG.md")
    extract.add_argument("--version", default="", help="Version to extract (defaults to VERSION file)")
    extract.add_argument("--format", choices=("markdown", "json"), default="markdown")
    extract.set_defaults(func=cmd_extract)

    unreleased = subparsers.add_parser("unreleased-prs", help="List commits on HEAD not yet on main")
    unreleased.add_argument("--base", default="origin/main", help="Base ref to compare against")
    unreleased.set_defaults(func=cmd_unreleased_prs)

    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
