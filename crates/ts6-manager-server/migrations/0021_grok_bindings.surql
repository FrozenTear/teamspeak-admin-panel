-- Encrypted Grok Bot bindings and one-time pairing nonces.
-- webhookSecretEnc holds a grokenc: AES-256-GCM envelope, never a raw secret.
-- Pairing nonces are stored as SHA-256 hashes.

DEFINE TABLE grok_user_binding SCHEMAFULL;
DEFINE FIELD tsServerUid ON grok_user_binding TYPE string;
DEFINE FIELD tsUserUid ON grok_user_binding TYPE string;
DEFINE FIELD webhookUrl ON grok_user_binding TYPE string;
DEFINE FIELD webhookSecretEnc ON grok_user_binding TYPE string;
DEFINE FIELD botAliases ON grok_user_binding TYPE array<string> DEFAULT [];
DEFINE FIELD sharedAllowlist ON grok_user_binding TYPE array<string> DEFAULT [];
DEFINE FIELD voiceWakeEnabled ON grok_user_binding TYPE bool DEFAULT false;
DEFINE FIELD visionOptInAllowed ON grok_user_binding TYPE bool DEFAULT false;
DEFINE FIELD lastVerifiedAt ON grok_user_binding TYPE option<datetime>;
DEFINE INDEX grok_user_binding_uid ON grok_user_binding FIELDS tsServerUid, tsUserUid UNIQUE;

DEFINE TABLE grok_server_binding SCHEMAFULL;
DEFINE FIELD tsServerUid ON grok_server_binding TYPE string;
DEFINE FIELD webhookUrl ON grok_server_binding TYPE string;
DEFINE FIELD webhookSecretEnc ON grok_server_binding TYPE string;
DEFINE FIELD lastVerifiedAt ON grok_server_binding TYPE option<datetime>;
DEFINE INDEX grok_server_binding_uid ON grok_server_binding FIELDS tsServerUid UNIQUE;

DEFINE TABLE grok_pairing_nonce SCHEMAFULL;
DEFINE FIELD nonceHash ON grok_pairing_nonce TYPE string;
DEFINE FIELD tsServerUid ON grok_pairing_nonce TYPE string;
DEFINE FIELD tsUserUid ON grok_pairing_nonce TYPE string;
DEFINE FIELD serverDisplayName ON grok_pairing_nonce TYPE option<string>;
DEFINE FIELD userDisplayName ON grok_pairing_nonce TYPE option<string>;
DEFINE FIELD clientId ON grok_pairing_nonce TYPE option<int>;
DEFINE FIELD expiresAt ON grok_pairing_nonce TYPE datetime;
DEFINE FIELD consumed ON grok_pairing_nonce TYPE bool DEFAULT false;
DEFINE INDEX grok_pairing_nonce_hash ON grok_pairing_nonce FIELDS nonceHash UNIQUE;
