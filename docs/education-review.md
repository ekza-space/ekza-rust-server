# Approving a classroom computer

The default admission list is empty. A Hub login attributes work to an account. It cannot grant access to learners. A public client with a valid model name and digest can still be modified. Only approve installations you have inspected and trust to receive private material. Never supply an Ekza subject key to a volunteer. The keys are reserved for operators who run the reviewer and the stage.

## Operator procedure

Check the owner, worker code, local Ollama endpoint, installed build and handling of learner data on the machine. Run the multilingual acceptance and rejection checks against that deployment. If the host cannot be checked, leave it pending.

The operator needs the installation identifier. On the inspected host, print only the registration digest using the following command. Never share the grant file itself.

```sh
tr -d '\r\n' < "$HOME/.config/ekza-teachers/volunteer.grant" | sha256sum
```

Open the relay's `DATA_DIR/education.sqlite3` locally. Set the parameter `:tag` to the 64 hexadecimal characters of that identifier as text. Check the returned owner against the signed-in profile and the expiry before inserting. The insertion must affect exactly one row. An expired or revoked installation needs a new review. Changes take effect when the volunteer restarts the worker.

```sql
SELECT name,account,datetime(expires,'unixepoch') FROM equipment
WHERE hex(digest)=upper(:tag) AND official=0 AND expires>unixepoch();

INSERT INTO reviewed_installations(digest,build)
SELECT digest,'5571076f3d70050487b26b341705799e0ab29b808164f90d20d4cf84f699d251'
FROM equipment WHERE hex(digest)=upper(:tag) AND official=0 AND expires>unixepoch();
SELECT changes();
```

For manual suspension use the following statement. The scheduler checks access again before assigning a question and before delivering a reviewed answer.

```sql
DELETE FROM reviewed_installations WHERE hex(digest)=upper(:tag);
```

## Delivery

A volunteer can only receive opt-in, nonpublic questions. Their draft and the original question go to a designated reviewer with a separate lease. A verdict from any other socket has no authority. Missing reviews cannot release a draft. A negative review removes admission. The relay substitutes a fixed message, omits the exchange from the archive and gives no credit or learner strike. Review failures must be investigated before reapproval. A filter may give false positives or miss unsafe content.

When changing builds, update the model constants in the server and worker together. The old approvals do not transfer. The service cannot remotely prove that a machine ran the stated model or that its reported output token count was accurate. Do not use the leaderboard for financial settlement.
