# Tutorial: Auth0 + AWS S3 Setup

This tutorial walks through running `git-med-forge` with **Auth0 OIDC authentication** and **Amazon S3** for persistent repository trees and large medical imaging LFS binaries (DICOM / NIfTI), then pushing and cloning a private dataset with the `git-med` CLI.

---

## Prerequisites

- `git-med` CLI `v0.1.2+` installed (`git-med version`)
- Docker (or Rust `1.85+` to run `git-med-forge` from source)
- An [Auth0](https://auth0.com/) tenant with a database user
- An AWS account with an S3 bucket and IAM credentials

---

## Step 1: Configure Auth0

1. In the **Auth0 Dashboard**, create a **Regular Web Application** (or select an existing application).
2. Under **Settings → Basic Information**, copy `AUTH0_DOMAIN`, `AUTH0_CLIENT_ID`, and `AUTH0_CLIENT_SECRET`.
3. Under **Settings → Advanced Settings → Grant Types**, enable **Password** (`password-realm` / `password`).
4. Under **Authentication → Database**, confirm your database connection (default `Username-Password-Authentication`) is enabled for the application, and create a user under **User Management → Users**.

---

## Step 2: Configure Amazon S3 & IAM Permissions

1. Create a private S3 bucket (e.g., `my-git-med-datasets`) in your AWS region (e.g., `eu-north-1`).
2. Grant an IAM user/role `s3:ListBucket` on `arn:aws:s3:::my-git-med-datasets` and `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` on `arn:aws:s3:::my-git-med-datasets/*`.

---

## Step 3: Create `.env` and Start `git-med-forge`

```bash
GIT_MED_FORGE_HOST=0.0.0.0
GIT_MED_FORGE_PORT=8080
GIT_MED_FORGE_DATA_DIR=/data/repositories

GIT_MED_FORGE_MEMORY_DB=true
# Or set DSQL_CLUSTER_ENDPOINT for persistent Aurora DSQL

GIT_MED_FORGE_S3_ENABLED=true
GIT_MED_FORGE_S3_BUCKET=my-git-med-datasets
AWS_REGION=eu-north-1
AWS_ACCESS_KEY_ID=AKIA...
AWS_SECRET_ACCESS_KEY=...
GIT_PATH=git/
LFS_PATH=lfs/

GIT_MED_FORGE_AUTH0_ENABLED=true
AUTH0_DOMAIN=your-tenant.us.auth0.com
AUTH0_CLIENT_ID=your_auth0_client_id
AUTH0_CLIENT_SECRET=your_auth0_client_secret
AUTH0_CONNECTION=Username-Password-Authentication
```

Start with Docker:
```bash
docker pull ghcr.io/qomraio/git-med-forge:latest
docker run -d -p 8080:8080 \
  --env-file .env \
  -v git-med-forge-repos:/data/repositories \
  --name git-med-forge \
  ghcr.io/qomraio/git-med-forge:latest

curl http://localhost:8080/health
# git-med-forge ok
```

---

## Step 4: Authenticate, Create Private Repo, Push & Clone

```bash
# Authenticate with Auth0
git-med login --server http://localhost:8080 --username alice@example.com --password 'YourAuth0Password'
git-med whoami --server http://localhost:8080

# Initialize local dataset and generate DICOM data
git-med init neuro_study
cd neuro_study
git-med generate dicom . 2 1 3
git-med add
git-med commit -m "Initial Auth0 + S3 DICOM import"

# Provision private repo on server and push to S3
git-med remote create http://localhost:8080/alice/neuro_study.git --visibility private
git-med remote add origin http://localhost:8080/alice/neuro_study.git
git-med push origin main

# Clone into a fresh folder (downloads LFS DICOMs via presigned S3 URLs)
cd ..
git-med clone http://localhost:8080/alice/neuro_study.git neuro_study_clone

# Log out and verify anonymous clone is rejected
git-med logout --server http://localhost:8080
git-med clone http://localhost:8080/alice/neuro_study.git neuro_study_unauth
```
