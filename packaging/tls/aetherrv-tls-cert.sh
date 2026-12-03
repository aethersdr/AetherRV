#!/bin/bash
# The gateway's HTTPS certificate (owner, 2026-12-03). Run as root by aetherrv-tls-cert.service, from its timer, or
# by hand after signing this console in to Tailscale: systemctl start aetherrv-tls-cert.service
#
# `tailscale cert` gets this console's own <name>.<tailnet>.ts.net certificate from Let's Encrypt. That needs HTTPS
# Certificates turned on for the tailnet, and the name then appears in the public Certificate Transparency logs.
# tailscaled keeps the certificate and renews it when it nears its end. This copies it to $DIR (root:aetherrv 0640,
# beside secrets.toml, not under /var/lib/aetherrv) when it changed: each file is written beside its final name and
# renamed over it, the key first. The gateway notices within a minute and serves it without a restart.
# The name comes from tailscaled each run, so neither it nor the tailnet's name is written anywhere in this tree.
set -euo pipefail
DIR=${AETHERRV_TLS_DIR:-/etc/aetherrv/tls}
name=$(tailscale status --json | jq -r '.CertDomains[0] // empty')
if [ -z "$name" ]; then
  echo "no certificate name from Tailscale: is this console signed in, with HTTPS Certificates on for the tailnet?" >&2
  exit 1
fi
install -d -o root -g aetherrv -m 750 "$DIR"
tmp=$(mktemp -d "$DIR/.new.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
tailscale cert --cert-file "$tmp/cert.pem" --key-file "$tmp/key.pem" "$name" 2>&1 | grep -v '^Wrote ' >&2 || true
[ -s "$tmp/cert.pem" ] && [ -s "$tmp/key.pem" ] || { echo "tailscale cert wrote no certificate" >&2; exit 1; }
chown root:aetherrv "$tmp/cert.pem" "$tmp/key.pem"
chmod 640 "$tmp/cert.pem" "$tmp/key.pem"
expires=$(openssl x509 -noout -enddate -in "$tmp/cert.pem" 2>/dev/null | cut -d= -f2 || true)
if cmp -s "$tmp/cert.pem" "$DIR/cert.pem" && cmp -s "$tmp/key.pem" "$DIR/key.pem"; then
  echo "certificate unchanged (expires ${expires:-?})"
  exit 0
fi
mv -f "$tmp/key.pem" "$DIR/key.pem"
mv -f "$tmp/cert.pem" "$DIR/cert.pem"
echo "certificate updated (expires ${expires:-?}); the gateway serves it within a minute"
