#!/usr/bin/env bash
# A throwaway Dovecot for the IMAP tests, run by the docker CLI of the current context.
#
#   eval "$(tests/dovecot/up.sh)"    start it, replacing an earlier one, and set the variables
#   tests/dovecot/up.sh down         remove it
#
# It accepts any user name with the password below and listens on 127.0.0.1 only.
# FINCHPOST_DOVECOT_NAME names the container, to run a second one beside the first.
set -euo pipefail

name=${FINCHPOST_DOVECOT_NAME:-finchpost-test-dovecot}
# It goes into a path that is removed and into a docker filter, which is a regex.
if [[ ! $name =~ ^[[:alnum:]][[:alnum:]_-]*$ ]]; then
    echo "FINCHPOST_DOVECOT_NAME: only letters, digits, - and _" >&2
    exit 1
fi
image=dovecot/dovecot:2.4.5
# Also in crates/finchpost-core/tests/common/mod.rs.
password=finchpost-test
label=org.finchpost.test
dir=$(cd "$(dirname "$0")/../.." && pwd)/target/$name

# Only a container this script made.
if [ -n "$(docker ps -aq --filter "name=^/$name\$" --filter "label=$label")" ]; then
    docker rm -f -v "$name" >/dev/null
fi
if [ "${1:-}" = down ]; then
    exit 0
fi

rm -rf "$dir"
mkdir -p "$dir"
(
    cd "$dir"
    # A config of its own: older OpenSSL adds its default extensions to those of -addext.
    printf '%s\n' '[req]' 'distinguished_name=dn' 'x509_extensions=ca' '[dn]' '[ca]' \
        'basicConstraints=critical,CA:TRUE' 'keyUsage=critical,keyCertSign' >ca.cnf
    openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj '/CN=Finchpost test CA' \
        -config ca.cnf -keyout ca.key -out ca.pem
    # Clients refuse a CA certificate as the server's own, so it is signed separately.
    openssl req -newkey rsa:2048 -nodes -subj /CN=localhost -keyout test.key -out server.csr
    printf '%s\n' 'subjectAltName=DNS:localhost,IP:127.0.0.1' 'basicConstraints=CA:FALSE' \
        'extendedKeyUsage=serverAuth' >server.ext
    openssl x509 -req -days 7 -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
        -extfile server.ext -out test.crt
    # Dovecot does not run as the owner of the copied files.
    chmod 644 test.key test.crt
    printf '%s\n' 'auth_allow_cleartext = yes' 'auth_failure_delay = 0' 'ssl_server {' \
        '  cert_file = /etc/dovecot/ssl/test.crt' '  key_file = /etc/dovecot/ssl/test.key' '}' \
        >zz-test.conf
) >"$dir.log" 2>&1 || {
    cat "$dir.log" >&2
    exit 1
}

# Files are copied rather than mounted: an engine in a VM may not see this directory.
docker create --name "$name" --label "$label" -e "USER_PASSWORD={PLAIN}$password" \
    -p 127.0.0.1::31143 -p 127.0.0.1::31993 "$image" >/dev/null
docker cp "$dir/test.crt" "$name:/etc/dovecot/ssl/test.crt"
docker cp "$dir/test.key" "$name:/etc/dovecot/ssl/test.key"
docker cp "$dir/zz-test.conf" "$name:/etc/dovecot/conf.d/zz-test.conf"
docker start "$name" >/dev/null

port() {
    docker port "$name" "$1" | head -n 1 | sed 's/.*://'
}
imap=127.0.0.1:$(port 31143/tcp)
imaps=127.0.0.1:$(port 31993/tcp)

# Ready once a real login works, plain and over TLS.
ready() {
    curl -sS --max-time 5 --user "ready:$password" "imap://$imap/" &&
        curl -sS --max-time 5 --user "ready:$password" --cacert "$dir/ca.pem" "imaps://$imaps/"
}
tries=0
until ready >"$dir.log" 2>&1; do
    tries=$((tries + 1))
    if [ "$tries" -ge 60 ]; then
        echo "Dovecot did not become ready:" >&2
        cat "$dir.log" >&2
        docker logs "$name" >&2
        exit 1
    fi
    sleep 1
done

for variable in "FINCHPOST_TEST_IMAP=$imap" "FINCHPOST_TEST_IMAPS=$imaps" \
    "FINCHPOST_TEST_CA=$dir/ca.pem"; do
    # Quoted for the eval: the path may hold anything.
    printf 'export %s=%q\n' "${variable%%=*}" "${variable#*=}"
    if [ -n "${GITHUB_ENV:-}" ]; then
        echo "$variable" >>"$GITHUB_ENV"
    fi
done
