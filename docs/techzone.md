# Running a PoC on an IBM TechZone OpenShift cluster

This is the end-to-end procedure that IBM sellers and technical specialists follow to host an MSR
proof of concept that a client can reach over the internet.

## 1. Reserve a cluster

1. In [IBM TechZone](https://techzone.ibm.com), open the **Certified Base OpenShift Clusters**
   collection and pick **OpenShift Cluster OCPv IBM Cloud**. It comes with a public ingress, so
   the routes are reachable from the client's network.
2. Choose the purpose:
   - **Practice / Self-Education** for your own tests (short duration);
   - **Pilot** (or another customer-facing purpose) for a client PoC. TechZone asks for the
     **opportunity number**, and the reservation is logged as a technical sales activity on it.
3. Pick any offered size. The full stack requests about **2 vCPU and 5 GB of memory**, plus
   20 GB of persistent storage, so the smallest worker configuration is enough.
4. Review the summary page and submit. Provisioning usually takes 1 to 3 hours, and you get an
   email when the cluster is **Ready**.

> TechZone sometimes pauses provisioning (a "Circuit Breaker" banner on the reservation form).
> When it does, retry later. Existing reservations are not affected.

## 2. Plan the duration

Pilot reservations run for **one week** and can be **extended week by week** up to the limit shown
on the reservation. Put a reminder in your calendar: open **My reservations > Extend** before each
end date. An expired cluster is deleted with everything on it.

To rebuild a cluster from scratch at any time, keep your profile folder:
`msrkit deploy <profile>` on a new cluster restores the full PoC, with the same packages,
configuration and seed data.

## 3. Log in

On the reservation page (**My reservations > your cluster**), open the **OpenShift console** with
the cluster-admin credentials listed there. Then:

1. Click your user name (top right), then **Copy login command**, then **Display token**.
2. Run the `oc login --token=sha256~... --server=https://api...:6443` command it shows.
3. Check with `oc whoami`. You should be `kube:admin` or another cluster admin.

## 4. Deploy

```bash
./msrkit deploy profiles/my-poc
./msrkit credentials --show
```

`msrkit` builds the MSR image locally and pushes it to the cluster's internal registry, which it
exposes for you. It then deploys the stack and prints the public URLs, which look like
`https://msr-<namespace>.apps.<cluster>.<domain>/`.

Check that the URLs open from a network outside IBM (for example a phone on 4G) before you send
them to the client.

## 5. Hand over to the client

Send the following, with passwords through a secure channel only and never in the same email as
the URLs:

- the MSR URL and its API paths (for example `https://msr-.../rad/<api>` or `/restv2/...`), user
  `Administrator`;
- the Grafana URL (user `admin`) if they monitor the PoC;
- the end date of the reservation;
- the data rule: **fictitious or anonymised data only** on TechZone.

If the client points the PoC at their own test systems, two things to know:

- **Outbound calls** from MSR to their systems leave the cluster from its egress IPs. To get the
  addresses the client needs to allow-list, run
  `oc -n <ns> exec deploy/msr -- curl -s https://ifconfig.me`.
- **Inbound calls** from their systems to MSR (webhooks, callbacks) use the MSR route URL. If
  they want to restrict access by IP, set `ROUTE_ALLOWED_CIDRS` in the profile.

To let the client change endpoints themselves, give them a namespace-scoped account (see the
README, "Giving the client access to change endpoints"), or change them on request with
`msrkit env KEY=VALUE`.

## 6. End of the PoC

```bash
./msrkit destroy -n <namespace>     # or let the reservation expire
```

Then delete the reservation in TechZone if it is still running, so the capacity goes back to the
pool.
