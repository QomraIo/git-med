---
title: "Tutorial: Auth0 + AWS S3 Setup"
description: End-to-end guide for running git-med-forge with Auth0 OIDC authentication and Amazon S3 cloud storage for medical imaging datasets
---

This tutorial walks through running `git-med-forge` with **Auth0 OIDC authentication** and **Amazon S3** for persistent repository trees and large medical imaging LFS binaries (DICOM / NIfTI), then pushing and cloning a private dataset with the `git-med` CLI.

---

## Architecture Overview

When both Auth0 and S3 are configured on `git-med-forge`:

- **Auth0 OIDC**: `git-med login` exchanges username/password with Auth0 (`/oauth/token`) for an RS256-signed JWT (`id_token` / `access_token`), caches it in `~/.git-med/credentials`, and `git-med-forge` validates every request against `https://<AUTH0_DOMAIN>/.well-known/jwks.json`.
- **Amazon S3**:
  - Repository metadata, refs, and commit/tree objects are synced to `s3://<GIT_MED_FORGE_S3_BUCKET>/<GIT_PATH><owner>/<repo>/...` (default `git/`).
  - Raw medical binary payloads (LFS) are uploaded and downloaded directly between `git-med` and S3 using short-lived presigned URLs under `s3://<GIT_MED_FORGE_S3_BUCKET>/<LFS_PATH><owner>/<repo>/<blake3_hash>` (default `lfs/`).

---

## Prerequisites

- `git-med` CLI `v0.1.2+` installed (`git-med version`)
- Docker (or Rust `1.85+` to run `git-med-forge` from source)
- An [Auth0](https://auth0.com/) tenant with a database user
- An AWS account with an S3 bucket and IAM credentials

---

## Step 1: Configure Auth0

1. In the **Auth0 Dashboard**, create a **Regular Web Application** (or select an existing application).
2. Under **Settings → Basic Information**, copy:
   - **Domain** → `AUTH0_DOMAIN` (e.g., `your-tenant.us.auth0.com`)
   - **Client ID** → `AUTH0_CLIENT_ID`
   - **Client Secret** → `AUTH0_CLIENT_SECRET`
3. Under **Settings → Advanced Settings → Grant Types**, enable **Password** (allows `git-med login` to exchange credentials via `password-realm` / `password` grant).
4. Under **Authentication → Database**, confirm a database connection (by default `Username-Password-Authentication`) is enabled for your application.
5. Under **User Management → Users**, create a test user (for example `alice@example.com`) and set a password.

---

## Step 2: Configure Amazon S3 & IAM Permissions

1. Create a private S3 bucket (for example, `my-git-med-datasets`) in your preferred AWS region (for example, `eu-north-1`).
2. Create an IAM user (or role) with an access key and attach a policy scoped to that bucket:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "GitMedBucketList",
      "Effect": "Allow",
      "Action": ["s3:ListBucket"],
      "Resource": ["arn:aws:s3:::my-git-med-datasets"]
    },
    {
      "Sid": "GitMedObjectReadWrite",
      "Effect": "Allow",
      "Action": [
        "s3:GetObject",
        "s3:PutObject",
        "s3:DeleteObject"
      ],
      "Resource": ["arn:aws:s3:::my-git-med-datasets/*"]
    }
  ]
}
```

3. Record `GIT_MED_FORGE_S3_BUCKET`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, and `AWS_SECRET_ACCESS_KEY`.

---

## Step 3: Create `.env` and Start `git-med-forge`

Create a `.env` file (keep it out of version control):

```bash
# Server bind settings
GIT_MED_FORGE_HOST=0.0.0.0
GIT_MED_FORGE_PORT=8080
GIT_MED_FORGE_DATA_DIR=/data/repositories

# Database: use true for quick testing, or omit and set DSQL_CLUSTER_ENDPOINT for Aurora DSQL
GIT_MED_FORGE_MEMORY_DB=true
# DSQL_CLUSTER_ENDPOINT=your-cluster.dsql.eu-north-1.on.aws

# AWS S3 storage (auto-enables S3 when GIT_MED_FORGE_S3_BUCKET is set; leave local_storage disabled)
GIT_MED_FORGE_S3_ENABLED=true
GIT_MED_FORGE_S3_BUCKET=my-git-med-datasets
AWS_REGION=eu-north-1
AWS_ACCESS_KEY_ID=AKIA...
AWS_SECRET_ACCESS_KEY=...
GIT_PATH=git/
LFS_PATH=lfs/

# Auth0 OIDC authentication
GIT_MED_FORGE_AUTH0_ENABLED=true
AUTH0_DOMAIN=your-tenant.us.auth0.com
AUTH0_CLIENT_ID=your_auth0_client_id
AUTH0_CLIENT_SECRET=your_auth0_client_secret
AUTH0_CONNECTION=Username-Password-Authentication
```

### Run via Docker
```bash
docker pull ghcr.io/qomraio/git-med-forge:latest

docker run -d -p 8080:8080 \
  --env-file .env \
  -v git-med-forge-repos:/data/repositories \
  --name git-med-forge \
  ghcr.io/qomraio/git-med-forge:latest
```

### Or Run from Source
```bash
git clone https://github.com/QomraIo/git-med-forge.git
cd git-med-forge
# Place your .env file in this directory, then:
cargo run --release
```

### Verify Startup & Health
```bash
curl http://localhost:8080/health
# git-med-forge ok

docker logs --tail 20 git-med-forge
```
Confirm the startup logs show both backends active:
- `Initializing S3 storage backend: bucket='my-git-med-datasets', ...`
- `Initializing Auth0 OIDC verification: domain='your-tenant.us.auth0.com'`

---

## Step 4: Log In with Auth0 via `git-med`

Authenticate with your Auth0 user credentials:

```bash
git-med login \
  --server http://localhost:8080 \
  --username alice@example.com \
  --password 'YourAuth0Password'
```

Verify your active session:
```bash
git-med whoami --server http://localhost:8080
```

`git-med` stores the Auth0 JWT in `~/.git-med/credentials` under the `http://localhost:8080` origin and automatically attaches `Authorization: Bearer <token>` to subsequent requests.

---

## Step 5: Create a Private Dataset, Commit DICOM Data, and Push to S3

Initialize a local medical dataset, generate synthetic DICOM files, commit them, provision a **private** remote repository, and push:

```bash
# 1. Initialize local repository and generate sample DICOM series
git-med init neuro_study
cd neuro_study
git-med generate dicom . 2 1 3

# 2. Stage and commit (extracts DICOM metadata and stages raw binaries for LFS)
git-med add
git-med commit -m "Initial Auth0 + S3 DICOM import"

# 3. Create a private repository on git-med-forge
git-med remote create http://localhost:8080/alice/neuro_study.git \
  --visibility private \
  --description "Private Auth0 + S3 DICOM study"

# 4. Add origin remote and push (uploads metadata packfile + raw DICOMs via S3 presigned URLs)
git-med remote add origin http://localhost:8080/alice/neuro_study.git
git-med push origin main
```

When `git-med push` runs:
1. `git-med` requests presigned S3 upload URLs from `POST /alice/neuro_study.git/lfs/upload-urls` (authorized with your Auth0 JWT).
2. Raw `.dcm` files upload directly to S3 under `s3://my-git-med-datasets/lfs/alice/neuro_study/<blake3_hash>`.
3. Commit and metadata trees push via Git Smart HTTP and sync to `s3://my-git-med-datasets/git/alice/neuro_study/...`.

---

## Step 6: Clone & Verify Private RBAC Enforcement

### 1. Clone as Authenticated Owner (Succeeds)
```bash
cd ..
git-med clone http://localhost:8080/alice/neuro_study.git neuro_study_clone
ls -la neuro_study_clone
```
`git-med clone` downloads the repository tree, requests presigned S3 download URLs (`POST /alice/neuro_study.git/lfs/download-urls`), verifies every downloaded file's BLAKE3 hash, and materializes the DICOM files on disk.

### 2. Log Out and Verify Anonymous Access Is Blocked
```bash
git-med logout --server http://localhost:8080

# Attempting to clone the private repository without credentials is rejected
git-med clone http://localhost:8080/alice/neuro_study.git neuro_study_unauth
```
Because the repository visibility is `private`, unauthenticated requests are rejected by `git-med-forge` RBAC without issuing S3 download URLs.

---

## Troubleshooting

- **`Login failed: Invalid username or password` with Auth0 enabled**:
  - Verify `AUTH0_CLIENT_SECRET` is set in `.env` and that the **Password** grant type is enabled on your Auth0 application.
  - Check that `AUTH0_CONNECTION` matches the exact name of your Auth0 database connection (default `Username-Password-Authentication`).
- **`S3 storage is disabled on remote server` (`HTTP 501`)**:
  - Confirm `GIT_MED_FORGE_S3_BUCKET` is non-empty and `GIT_MED_FORGE_S3_ENABLED` is not set to `false`.
  - Do not pass `--local_storage` if you intend to enforce S3-only storage; without `--local_storage`, `git-med-forge` fails closed whenever S3 is misconfigured.
- **Presigned S3 upload/download `403 SignatureDoesNotMatch` or region error**:
  - Make sure `AWS_REGION` matches the actual region of `GIT_MED_FORGE_S3_BUCKET` and that the IAM key has `s3:PutObject`, `s3:GetObject`, `s3:ListBucket`, and `s3:DeleteObject` permissions.
