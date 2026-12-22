# Continuous deployment to EC2

Merging to `main` deploys the backend to `backend.sketchflow.online`:

1. **Build and test.** The **Build Linux release** workflow builds the binary
   and runs the unit tests. If either fails, nothing is deployed.
2. **Upload.** The deploy job signs in to AWS with GitHub's OIDC token, so no
   AWS keys are stored in GitHub. It uploads the release to a private bucket.
3. **Install.** AWS Systems Manager (SSM) runs `deploy/install-release.sh` on the
   server. SSH isn't used.
4. **Check.** The new version has 2 minutes to answer `/health`. If it doesn't,
   the previous release goes back and the workflow fails.

The database is backed up first when a release has new migrations. Pushes that
change only Markdown files don't deploy. Runs on `main` go one at a time, and if
several are waiting only the newest runs.

## Set up once

Until these steps are done the deploy job is skipped, and releases go out with
[the manual procedure](./manual-ec2-deployment.md).

### 1. Check that SSM can reach the server

In the AWS console, open **Systems Manager → Fleet Manager** in the server's
region. The instance must be listed as **Online**. If it isn't, attach the
`AmazonSSMManagedInstanceCore` policy to the instance's IAM role and wait a few
minutes.

### 2. Create the AWS resources

Open **CloudFormation → Create stack → With new resources** in the same region
and upload [`deploy/aws/github-deploy.yml`](../deploy/aws/github-deploy.yml).
Name it `sketchflow-backend-deploy`, enter the instance ID and leave the rest.
If **IAM → Identity providers** already lists
`token.actions.githubusercontent.com`, set `CreateOidcProvider` to `no`.

It creates the OIDC provider, the release bucket (objects expire after 30 days)
and a role that only this repository's `main` branch can use. The role can
upload releases and run commands on this one instance.

GitHub's subject for this repository includes the owner and repository IDs. If
the repository is transferred or recreated, get the new prefix with the command
below and update the stack's `GitHubSubject`:

```bash
gh api repos/SRICKKY/sketchflow-backend/actions/oidc/customization/sub
```

### 3. Tell GitHub

Copy the values from the stack's **Outputs** tab. None of them are secret.

```bash
gh variable set AWS_REGION -R SRICKKY/sketchflow-backend --body "..."
gh variable set EC2_INSTANCE_ID -R SRICKKY/sketchflow-backend --body "..."
gh variable set DEPLOY_BUCKET -R SRICKKY/sketchflow-backend --body "..."
gh variable set AWS_DEPLOY_ROLE_ARN -R SRICKKY/sketchflow-backend --body "..."
```

Setting `AWS_DEPLOY_ROLE_ARN` turns deployment on, so set it last. To pause
deployment, delete it.

### 4. Try it

```bash
gh workflow run "Build Linux release" -R SRICKKY/sketchflow-backend --ref main
gh run watch -R SRICKKY/sketchflow-backend
```

## Go back to an earlier version

Open that version's run in the **Actions** tab and re-run its **Deploy to
production** job. Build artifacts are kept for 14 days. For an older one, revert
the commit on `main`, or point `/opt/sketchflow-backend/current` at a release
still on the server, as in
[the manual rollback](./manual-ec2-deployment.md#5-roll-back-if-verification-fails).

Going back doesn't undo migrations. The API starts even if the database has
migrations it doesn't know, so older code must still work with the newer schema:
add columns and tables first, and remove old ones in a later release. Releases
built before continuous deployment was added don't start on a newer schema.

## On the server

| What | Where |
|---|---|
| Running release | `/opt/sketchflow-backend/current` |
| Releases | `/opt/sketchflow-backend/releases/git-<commit>-<run>-<attempt>` (last 5 kept; manual ones aren't touched) |
| Backups before migrations | `/var/backups/sketchflow-backend` (last 10 kept) |
| Settings | `/etc/sketchflow-backend.env` (never changed by a deployment) |

```bash
sudo systemctl status sketchflow-backend
sudo journalctl -u sketchflow-backend -n 100 --no-pager
```

A new environment variable has to be added to the settings file before the
release that needs it is merged.

To restore a backup, stop the service and use `pg_restore --clean --if-exists`.
This replaces everything written since the backup.
