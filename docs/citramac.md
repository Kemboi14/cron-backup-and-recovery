# Example: Citramac's k3s servers (demo, live)

On these servers, PostgreSQL runs in a pod and its data sits in the encrypted
vault (`citramac-vault`). This config runs the PostgreSQL tools inside the pod
and keeps the backups inside the vault. It also waits for an auto-deploy to
finish, so it never dumps during a migration.

`/etc/cron-backup/backup.conf` on demo (on live, change `NAME` and the remote
path):

```
NAME=citramac-demo
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml

# Unix socket inside the pod, as the bootstrap superuser: row-level security
# hides no tenant's rows from it, and no password is needed.
DATABASE_URL="postgresql:///citramac?user=citramac"
PG_EXEC="kubectl -n citramac exec -i deploy/citramac-postgres --"
FOLDERS="/opt/citramac/mediafiles"

BACKUP_ROOT=/opt/citramac/backups
REQUIRE_MOUNT=/opt/citramac
WAIT_LOCK=/run/citramac-autodeploy.lock
DRILL_SPACE_PATH=/var/lib/rancher
CORE_TABLES="tenancy_organization accounts_user django_migrations"

OFFSITE_REMOTE=offsite:citramac-backups/demo
AGE_RECIPIENTS=/etc/cron-backup/citramac.recipients
```

The dump keeps owners and grants. That matters here, because the app connects
as `citramac_app` and reaches its tables only through grants. `roles.sql`
recreates `citramac_app` without its password. After restoring onto a new
server, set the password again from the Secret's `DATABASE_URL`:

```
kubectl -n citramac exec -it deploy/citramac-postgres -- psql -U citramac -d postgres -c '\password citramac_app'
```

To restore onto a server, stop the app first:

```
citramac-autodeploy pause
kubectl -n citramac scale deploy/citramac-backend deploy/citramac-celery-worker deploy/citramac-celery-beat --replicas=0
cron-backup restore <set> --db "postgresql:///citramac?user=citramac" --force --files /opt/citramac/restored
# move /opt/citramac/restored/mediafiles into /opt/citramac/mediafiles, then:
kubectl -n citramac scale deploy/citramac-backend deploy/citramac-celery-worker deploy/citramac-celery-beat --replicas=1
citramac-autodeploy resume
```

`--force` restores over the existing tables. For a clean restore, drop and
recreate the `citramac` database first, owned by `citramac`.
