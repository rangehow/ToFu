"""Development TLS certificate ownership for the Quart/Hypercorn runtime."""

from __future__ import annotations

import datetime
import ipaddress
import logging
import os
import socket
from collections.abc import Callable, Mapping

from lib.runtime._rust_bridge import call as _rust_call
from lib.runtime.runtime_paths import data_root as runtime_data_root

BootReporter = Callable[..., object]


def _noop_boot(_message: str, *_args: object) -> None:
    return None


def ensure_tls_certificates(
    certfile: str = '', keyfile: str = '', bind_host: str = '',
    *, data_root: str | None = None, environ: Mapping[str, str] | None = None,
    logger: logging.Logger | None = None, boot: BootReporter | None = None,
) -> tuple[str, str]:
    """Reuse or create a local certificate pair for explicit direct TLS."""
    log = logger or logging.getLogger('server.tls')
    report = boot or _noop_boot
    env = os.environ if environ is None else environ

    plan = _rust_call('server.tls.plan_cert_paths', {
        'certfile': certfile or '', 'keyfile': keyfile or '',
        'certfile_exists': bool(certfile and os.path.isfile(certfile)),
        'keyfile_exists': bool(keyfile and os.path.isfile(keyfile)),
        'data_root': '' if (certfile and keyfile) else (data_root or runtime_data_root()),
    })
    if plan['action'] == 'use_provided':
        log.info('[TLS] Using provided certs: %s, %s', plan['cert_path'], plan['key_path'])
        return plan['cert_path'], plan['key_path']

    cert_dir, cert_path, key_path = plan['cert_dir'], plan['cert_path'], plan['key_path']
    if os.path.isfile(cert_path) and os.path.isfile(key_path):
        log.info('[TLS] Reusing existing self-signed certs at %s', cert_dir)
        return cert_path, key_path

    report('Generating self-signed TLS certificate for HTTP/2…')
    try:
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import rsa
        from cryptography.x509.oid import NameOID

        os.makedirs(cert_dir, exist_ok=True)
        hostname = socket.gethostname()
        local_addresses: list[str] = []
        try:
            for info in socket.getaddrinfo(hostname, None):
                if info[4][0]:
                    local_addresses.append(info[4][0])
        except OSError as exc:
            log.debug('[TLS] local-address discovery skipped: %s', exc)

        san_plan = _rust_call('server.tls.plan_sans', {
            'hostname': hostname, 'fqdn': socket.getfqdn(),
            'bind_host': bind_host or '',
            'extra_sans_csv': env.get('TOFU_TLS_SANS', ''),
            'local_addresses': local_addresses,
        })
        sans = [
            x509.IPAddress(ipaddress.ip_address(entry['value']))
            if entry['kind'] == 'ip' else x509.DNSName(entry['value'])
            for entry in san_plan['sans']
        ]
        key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, san_plan['subject_cn'])])
        now = datetime.datetime.now(datetime.timezone.utc)
        cert = (
            x509.CertificateBuilder()
            .subject_name(subject).issuer_name(subject)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(now).not_valid_after(now + datetime.timedelta(days=3650))
            .add_extension(x509.SubjectAlternativeName(sans), critical=False)
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(key, hashes.SHA256())
        )
        key_pem = key.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.TraditionalOpenSSL,
            encryption_algorithm=serialization.NoEncryption(),
        )
        descriptor = os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(descriptor, key_pem)
        finally:
            os.close(descriptor)
        with open(cert_path, 'wb') as cert_file:
            cert_file.write(cert.public_bytes(serialization.Encoding.PEM))

        log.info('[TLS] Generated self-signed cert at %s (valid 10 years; SAN=%s)',
                 cert_dir, san_plan['summary_csv'])
        report('TLS certificate ready (self-signed, valid 10 years).')
        return cert_path, key_path
    except ImportError as exc:
        raise RuntimeError(
            'TLS was requested but cryptography is not installed; '
            'install it with: pip install cryptography') from exc
    except Exception as exc:
        raise RuntimeError(f'TLS certificate generation failed: {exc}') from exc


__all__ = ['ensure_tls_certificates']
