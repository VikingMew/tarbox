FROM postgres:16-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends postgresql-16-pgaudit pgbackrest \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 0700 -o postgres -g postgres /var/lib/pgbackrest
COPY pgbackrest.conf /etc/pgbackrest/pgbackrest.conf
COPY audit.conf audit.sql /etc/tarbox/
COPY bootstrap.sh /docker-entrypoint-initdb.d/01-audit.sh
