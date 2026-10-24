"""Bounded recorded receipts and private, checksum-bound review inputs."""
from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path
import re
import urllib.error

from .adapters import redact
from .config import identifier

MAX_CONTEXT = 24000
MAX_FILES = 12
MAX_BYTES = 20 * 1024 * 1024


class ReviewEvidenceError(ValueError):
    def __init__(self, message, reason='evidence_unverified'):
        super().__init__(message)
        self.reason = reason


def _fetch(fetch, path):
    # Only transport failures from the read itself can be retried. A valid HTTP
    # response with the wrong identity or bytes remains an integrity failure.
    try:
        return fetch(path)
    except Exception as exc:
        status = getattr(exc, 'status', getattr(exc, 'code', None))
        temporary = status in (408, 429, 500, 502, 503, 504)
        network = status is None and (isinstance(exc, (urllib.error.URLError, ConnectionError, TimeoutError, OSError))
                                      or getattr(exc, 'transient', False) is True)
        if isinstance(exc, urllib.error.HTTPError):
            exc.close()
        reason = 'transport_unavailable' if temporary or network else 'evidence_unverified'
        raise ReviewEvidenceError('Recorded review evidence could not be read' if reason == 'transport_unavailable'
                                  else 'Recorded review evidence could not be verified', reason) from None


def recorded_context(jobs, artifact_metadata):
    """Keep recent evidence within the actual model budget, oldest first."""
    selected = []
    for job in reversed(jobs):
        result = job.get('result')
        if not isinstance(result, dict) or not result:
            continue
        data = result.get('data') if isinstance(result.get('data'), dict) else {}
        item = {key: job.get(key) for key in ('id', 'stage', 'status', 'cycle')}
        item.update(title=str(job.get('title', ''))[:240], summary=redact(result.get('summary', ''))[:1500])
        git = data.get('git', {})
        if isinstance(git, dict):
            item['git'] = {key: git[key] for key in ('base_commit', 'head') if isinstance(git.get(key), str)}
        for key in ('commands', 'evidence_commands'):
            records = data.get(key)
            if isinstance(records, list):
                item[key] = []
                for record in records[:30]:
                    if not isinstance(record, dict):
                        continue
                    safe = {key: record[key] for key in ('returncode', 'duration_s', 'error') if key in record}
                    safe['argv'] = [redact(str(arg))[:512] for arg in record.get('argv', [])[:30]]
                    item[key].append(safe)
        artifacts = []
        for reference in result.get('artifacts', [])[:MAX_FILES]:
            try:
                meta = artifact_metadata(reference.get('id', ''))
                if meta.get('job_id') != job['id'] or meta.get('sha256') != reference.get('sha256'):
                    continue
                if meta.get('suffix') not in ('.png', '.json'):
                    continue
                artifacts.append({key: meta[key] for key in ('id', 'name', 'sha256', 'job_id', 'run_id', 'project', 'suffix', 'size', 'machine') if key in meta})
            except (KeyError, OSError, ValueError, TypeError):
                continue
        if artifacts:
            item['artifacts'] = artifacts
        candidate = [item, *selected]
        if len(json.dumps(candidate, ensure_ascii=False)) > MAX_CONTEXT:
            # Oversized older results cannot displace newer verification.
            continue
        selected = candidate
        if len(selected) >= 24:
            break
    return selected


def download_review_inputs(job, head, output, fetch):
    """Only verified PNG/JSON from successful stages at this exact head."""
    try:
        return _download_review_inputs(job, head, output, fetch)
    except ReviewEvidenceError:
        raise
    except (ValueError, TypeError, KeyError, OSError, RecursionError):
        raise ReviewEvidenceError('Recorded review evidence is invalid or its private output is unavailable') from None


def _download_review_inputs(job, head, output, fetch):
    references = []
    seen = set()
    names = set()
    for context in reversed(job.get('context', [])):
        if context.get('status') != 'succeeded' or context.get('stage') not in ('implement', 'test') or context.get('git', {}).get('head') != head:
            continue
        for item in context.get('artifacts', []):
            name = (item.get('name', item.get('id')), item.get('suffix'))
            if item.get('id') not in seen and name not in names and item.get('suffix') in ('.png', '.json'):
                references.append(item); seen.add(item.get('id'))
                names.add(name)
    if len(references) > MAX_FILES:
        raise ReviewEvidenceError('Review evidence exceeds the file limit')
    if not references:
        return []
    output = Path(output)
    if output.is_symlink() or output.parent.is_symlink():
        raise ReviewEvidenceError('Review evidence directory may not be a symlink')
    output.mkdir(parents=True, exist_ok=True, mode=0o700)
    manifest = []; total = 0
    for item in references:
        artifact = identifier(item.get('id'), 'review artifact')
        digest = item.get('sha256')
        if not isinstance(digest, str) or not re.fullmatch('[a-f0-9]{64}', digest):
            raise ReviewEvidenceError('Invalid review evidence checksum')
        response = _fetch(fetch, '/api/v1/artifacts/' + artifact)
        if not isinstance(response, dict):
            raise ReviewEvidenceError('Invalid recorded review evidence response')
        if any(response.get(key) != value for key, value in (
                ('id', artifact), ('sha256', digest), ('run_id', job['run_id']),
                ('project', job['project']), ('job_id', item.get('job_id')), ('suffix', item['suffix']))):
            raise ReviewEvidenceError('Review evidence does not belong to the recorded source stage')
        raw = base64.b64decode(response.get('data', ''), validate=True)
        total += len(raw)
        if not raw or total > MAX_BYTES or hashlib.sha256(raw).hexdigest() != digest:
            raise ReviewEvidenceError('Review evidence checksum or byte limit differs')
        if item['suffix'] == '.png' and not raw.startswith(b'\x89PNG\r\n\x1a\n'):
            raise ReviewEvidenceError('Review image signature differs')
        if item['suffix'] == '.json':
            if len(raw) > 256 * 1024 or b'\x00' in raw:
                raise ReviewEvidenceError('Review JSON exceeds its text limit')
            json.loads(raw.decode('utf-8'))
        target = output / (artifact + item['suffix'])
        # Fresh per-attempt directory, exclusive creation, no arbitrary names.
        with target.open('xb') as stream:
            stream.write(raw)
        target.chmod(0o600)
        manifest.append({'name': redact(str(response.get('name', artifact)))[:160], 'path': str(target),
                         'sha256': digest, 'source_job_id': response['job_id'], 'source_head': head})
    return manifest
