"""Per-terminal password channel through a TLS-terminating relay.

The paired PC signs both ephemeral P-256 keys and the terminal ID. HKDF-SHA256
derives separate AES-GCM keys for prompts and answers. New keys on every attach.
"""
import base64
import os

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

from . import core


def encode(data):
    return base64.b64encode(data).decode("ascii")


def public(key):
    return encode(key.public_key().public_bytes(serialization.Encoding.DER,
                                                serialization.PublicFormat.SubjectPublicKeyInfo))


class Channel:
    def __init__(self, cfg, sid, phone):
        if not isinstance(phone, str) or len(phone) > 256:
            raise ValueError("Invalid phone key")
        peer = serialization.load_der_public_key(base64.b64decode(phone, validate=True))
        if not isinstance(peer, ec.EllipticCurvePublicKey) or not isinstance(peer.curve, ec.SECP256R1):
            raise ValueError("Invalid phone curve")
        key = ec.generate_private_key(ec.SECP256R1())
        transcript = f"AVS sudo v1\n{sid}\n{phone}\n{public(key)}".encode()
        signer = serialization.load_pem_private_key(core.tls_files(cfg)[1].read_bytes(), password=None)
        signature = signer.sign(transcript, ec.ECDSA(hashes.SHA256()))
        self.welcome = {"identity": public(signer), "key": public(key), "signature": encode(signature)}
        material = HKDF(hashes.SHA256(), 64, salt=None, info=transcript).derive(key.exchange(ec.ECDH(), peer))
        self.outgoing = AESGCM(material[:32])
        self.incoming = AESGCM(material[32:])

    def prompt(self, message):
        import json
        nonce = os.urandom(12)
        data = json.dumps(message).encode()
        return {"t": "sudo-sealed", "sealed": encode(nonce + self.outgoing.encrypt(nonce, data, None))}

    def password(self, rid, sealed):
        if not isinstance(sealed, str) or len(sealed) > 6000:
            raise ValueError("Invalid reply")
        packet = base64.b64decode(sealed, validate=True)
        return self.incoming.decrypt(packet[:12], packet[12:], rid.encode()).decode()
