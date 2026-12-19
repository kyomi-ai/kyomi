# Connecting to Google BigQuery

Kyomi supports three authentication methods for BigQuery. Choose the one that best fits your organization's security requirements and where Kyomi runs.

## Which authentication method should I use?

| Method | Best For | Setup Complexity |
|--------|----------|------------------|
| **Service Account** (default) | Shared team access, automation | Medium - create key in GCP Console |
| **Enterprise OAuth** | Organizations with Google Workspace | Advanced - configure OAuth consent screen |
| **Use this machine's Google credentials** | Self-hosted servers and the personal desktop app | Easy - run `gcloud auth application-default login` |

::: info
**Use this machine's Google credentials** (`adc`) is available only on self-hosted servers and the personal desktop app. Kyomi Cloud neither offers nor accepts it, because on hosted Kyomi the machine's credentials would resolve to Kyomi's own cloud identity.
:::

---

## Method 1: Service Account (Default)

Use a service account for shared, credential-based access. All workspace users will use the same service account. This is the default when no authentication mode is specified.

### Prerequisites

- Access to the [Google Cloud Console](https://console.cloud.google.com)
- Permission to create service accounts in your GCP project

### Step 1: Create a Service Account

1. Go to [IAM & Admin → Service Accounts](https://console.cloud.google.com/iam-admin/serviceaccounts)
2. Click **Create Service Account**
3. Enter a name (e.g., "kyomi-bigquery-access")
4. Click **Create and Continue**
5. Grant the following roles:
   - `BigQuery Data Viewer` - to read table data
   - `BigQuery Job User` - to run queries
   - `BigQuery Metadata Viewer` - to browse schemas (optional but recommended)
6. Click **Done**

### Step 2: Create a Key

1. Click on the service account you just created
2. Go to the **Keys** tab
3. Click **Add Key → Create new key**
4. Select **JSON** format
5. Click **Create** - the key file will download automatically

::: warning Security
Keep this JSON file secure. Anyone with this file has access to your BigQuery data. The key is encrypted at rest when stored in Kyomi.
:::

### Step 3: Configure in Kyomi

1. In the datasource modal, select **BigQuery** as the datasource type
2. Choose **Service Account** as the authentication method
3. Upload the JSON key file or paste its contents
4. Click **Validate & Discover Projects** to verify credentials and load available projects
5. Select your **Billing Project**
6. Click **Save**

---

## Method 2: Enterprise OAuth

Configure your own OAuth client for branded consent screens and per-user audit trails. This method requires Google Cloud Console access and is typically set up by IT administrators.

### Prerequisites

- Google Cloud project with BigQuery API enabled
- Permission to configure OAuth consent screens and create OAuth clients
- Domain ownership for production OAuth apps (or use internal-only apps for Google Workspace)

### Step 1: Configure OAuth Consent Screen

1. Go to [APIs & Services → OAuth consent screen](https://console.cloud.google.com/apis/credentials/consent)
2. Select **Internal** (for Google Workspace organizations) or **External**
3. Fill in your app information:
   - App name: Your company name or "Kyomi Analytics"
   - User support email: Your IT support email
   - Authorized domains: Add your company domain
4. Add scopes:
   - `https://www.googleapis.com/auth/bigquery`
   - `https://www.googleapis.com/auth/cloud-platform.read-only` (for project listing)
5. Complete the consent screen setup

### Step 2: Create OAuth Client

1. Go to [APIs & Services → Credentials](https://console.cloud.google.com/apis/credentials)
2. Click **Create Credentials → OAuth client ID**
3. Select **Web application**
4. Add authorized redirect URI:
   - `https://app.kyomi.ai/auth/oauth/bigquery-enterprise/callback`
5. Click **Create** and copy the **Client ID** and **Client Secret**

### Step 3: Configure in Kyomi

1. In the datasource modal, select **BigQuery** as the datasource type
2. Choose **Enterprise OAuth** as the authentication method
3. Enter the **Client ID** and **Client Secret**
4. Save the connection settings
5. Each user will need to click **Connect with Google** to authenticate

---

## Method 3: Use This Machine's Google Credentials (Self-Hosted and Desktop Only)

Use the Google Application Default Credentials (ADC) already present on the computer running Kyomi — no key to paste and no OAuth popup. Kyomi resolves them in Google's documented order:

1. the file named by `GOOGLE_APPLICATION_CREDENTIALS`, if set;
2. the gcloud application-default credentials file written by `gcloud auth application-default login`;
3. the metadata server on GCE, GKE and Cloud Run.

`authorized_user` gcloud logins, service-account files, impersonation (`gcloud auth application-default login --impersonate-service-account=...`) and the metadata server are supported. Workload identity federation (`external_account`) credentials are not.

### Prerequisites

- A self-hosted Kyomi server or the personal desktop app (not Kyomi Cloud)
- On the machine running Kyomi: a working login, normally from running `gcloud auth application-default login`

### Setup Steps

1. On the machine running Kyomi, sign in if you have not already:
   ```bash
   gcloud auth application-default login
   ```
2. In the datasource modal, select **BigQuery** as the datasource type
3. Choose **Use this machine's Google credentials** as the authentication method
4. Set **Billing Project** if needed. It is required when your gcloud login has no quota project; otherwise it is optional (you can also set the quota project with `gcloud auth application-default set-quota-project`)
5. Click **Validate & Discover Projects** to test the credentials and list available projects
6. Review the **Billing Project** (if set) and click **Save**

### What is stored

For the `adc` datasource authentication itself, Kyomi stores only the non-secret connection settings (`auth_mode: "adc"` and your optional billing project and catalog settings). No token, key file, credential content or file path is saved in Kyomi's database for that authentication; access tokens are kept only in the server process's memory cache, and a key file is used only when supplied through the `GOOGLE_APPLICATION_CREDENTIALS` environment variable of the Kyomi process. Separately, optional dedicated background catalog indexing credentials (`indexing_credentials`) may be stored in the connection configuration: choosing `adc` indexing stores only the secret-free marker `{"type": "adc"}`, while choosing a dedicated service-account key stores it encrypted in the database and masked in API responses.

### Self-hosted servers

On a self-hosted team server, an `adc` datasource runs as the Google Cloud identity the **server** runs as — for example the GKE workload-identity service account or the service account attached to the VM. That identity is shared by every user of every workspace on the server, exactly like a service-account datasource; only users who can manage datasources can create one, so the operator chooses the identity. For the datasource's ADC authentication itself, a key file is used only when provided through the server process's `GOOGLE_APPLICATION_CREDENTIALS` environment variable. (Optional dedicated background catalog indexing credentials are separate and may hold an encrypted service-account key.)

---

## Troubleshooting

### "Use this machine's Google credentials" fails

- **No login found or expired/revoked:** run `gcloud auth application-default login` on the machine running Kyomi (or on the self-hosted server's host), then click **Validate & Discover Projects** again.
- **Custom scopes:** if the login was created with custom `--scopes` that lack `cloud-platform`, run `gcloud auth application-default login` again without custom scopes.
- **Quota project denied:** run `gcloud auth application-default set-quota-project` with a project your account can use, or ask for the Service Usage Consumer role on that project.
- **Impersonation denied:** ask for the Service Account Token Creator role on the service account, or log in without impersonation.
- **Kyomi Cloud:** this mode is not offered or accepted on hosted Kyomi. Use Service Account or Enterprise OAuth instead.

### "Access Denied" or "Permission Denied" errors

- Verify your account has the required BigQuery roles in the GCP project
- For service accounts, ensure the roles are granted at the project level
- Check that the BigQuery API is enabled in your GCP project

### OAuth consent screen shows "unverified app" warning

This applies to [Method 2: Enterprise OAuth](#method-2-enterprise-oauth), where you've configured your own OAuth client.

- For internal apps: Use the "Internal" user type in OAuth consent screen settings
- For external apps: Submit your app for Google verification, or users can click "Advanced" → "Go to [app]"

### Can't see all projects in the dropdown

- Your account needs `resourcemanager.projects.get` permission on the projects
- Try typing the project ID directly if you know it

---

## Additional Resources

- [BigQuery Quickstart Guide](https://cloud.google.com/bigquery/docs/quickstarts)
- [BigQuery Access Control](https://cloud.google.com/bigquery/docs/access-control)
- [Understanding Service Accounts](https://cloud.google.com/iam/docs/service-accounts)
- [Application Default Credentials](https://cloud.google.com/docs/authentication/application-default-credentials)

---

[← Back to Docs](/docs/)
