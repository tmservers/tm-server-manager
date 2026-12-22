# Trackmania Server Manager (WIP)
The Goal of this project is to provide an unified backend for organizing all sort of trackmania tournaments.
Concretly it is implemented as a spacetimedb module allowing self-hosting or relying on a centrally hosted instance on spacetimes "maincloud".
This has a few advantages:
1. Unique identities for users and servers through trackmanias authentication.
2. Ability to generate a typed interface for multiple languages through spacetime.
3. Everything happening in matches gets recorded automatically and can be reconstructed.
4. Live updating weboscket based api for custom tournament frontends. 

## Project Structure
- `tm-server-types`: Provides type abstractions over GBX Remote 2 for use by all other crates or standalone.
- `tm-server-controller`: General purpose GBX Remote 2 protocol implementation. Used to interact with a Trackmania server over xml-rpc.
- `tm-server-bridge`: Implements a so called "sidecar" for spacetimedb taking the role of a "trackmania server as a db client". That means it subscribes to events from the server manager instance to synchronize the state and control the associated tm-server.
- `tm-server-manager`: SpacetimeDB module to host and configure Trackmania tournaments in a flexible and as unopinionated interface as possible. 
- `tm-server-manager-api-{ts|rs|cs}`: Houses the generated types from tm-server-manager in its own package to have a strong versioned dependency for clients developed for the project.

## Trackmania display names

The module reads the optional Trackmania OAuth application credentials
`NADEO_CLIENT_ID` and `NADEO_CLIENT_SECRET` from SpacetimeDB's module environment.
Supply both variables in the publishing shell or as repository secrets for
the release workflow. The dedicated server login used for monitoring is separate.
Keep the OAuth credentials out of client builds and tracked files.

The first client connection with credentials configured queues all existing
users whose names are blank. Each new unnamed account joins the same private
set. The worker requests up to 50 names every five seconds while work remains.
It retries missing results after an hour and backs off on rate limits.
A login, game server or successful lookup removes the account from the set.
When the set empties, scheduling stops. The worker never refreshes known names.

Without credentials, records still ingest and unnamed users retain their
numeric fallback. After provisioning credentials, reconnect a client and
verify the public `users` subscription before rolling out the panel update.

## Trackmania club tags and zones

Club tags and zones need a Trackmania service account, the OAuth application above
and dedicated server logins have no access to them. Create one on trackmania.com,
preferably with a separate Ubisoft account, and supply `NADEO_SERVICE_LOGIN` and
`NADEO_SERVICE_PASSWORD` the same way as the OAuth credentials.

The first client connection with credentials configured queues all existing users,
new ones join when they are created. The worker looks up 50 users every five
seconds while work remains and refreshes each user after a week. Rows that did not
change are not written. If Nadeo rejects an account, the worker isolates it and
tries it again after a day. Zones look like `World|Europe|Germany`.

# Docker Compose Example to connect a server.
The simplest way is `tmservers-aio`, one container with the bridge and a Trackmania server.
The server in it is patched to accept maps over the usual ~7 MB limit.
```yml
services:
  tm1:
    image: kistz/tmservers-aio:latest
    restart: unless-stopped
    ports:
      - 2350:2350/udp
      - 2350:2350/tcp
    environment:
      # The dedicated server account, from https://www.trackmania.com/player/dedicated-servers
      TM_MASTERSERVER_LOGIN: ''
      TM_MASTERSERVER_PASSWORD: ''
      # The account_id under which your server will be available. (can be obtained from trackmania.io)
      TM_ACCOUNT_ID: ''
      # Optional: TM_SERVER_NAME, TM_SERVER_PORT (2350), TM_FORCE_IP_ADDRESS
    volumes:
      - UserData:/server/UserData

volumes:
    UserData: {}
```
The bridge writes the server config on every start, restarts the server when it crashes or hangs and
keeps XML-RPC inside the container. If you change `TM_SERVER_PORT`, publish that port instead.

To run the server yourself, use the bridge on its own next to it:
```yml
services:
  # The standard trackmania server.
  tm1:
    image: evoesports/trackmania:latest
    restart: unless-stopped
    ports:
      - 2350:2350/udp
      - 2350:2350/tcp
    environment:
      TM_MASTERSERVER_LOGIN: ""
      TM_MASTERSERVER_PASSWORD: ""
      TM_SYSTEM_XMLRPC_ALLOWREMOTE: "True"
    volumes:
      - UserData:/server/UserData
  # The bridge required to connect. Acts as the server controller.
  tm1bridge:
    image: kistz/tmservers-bridge:latest
    restart: unless-stopped
    environment:
      # The url used to connect to the trackmania server. (match name to service name)
      TM_SERVER_URL: 'tm1:5000'
      # You have to put in the same credentials as for the server above. 
      TM_MASTERSERVER_LOGIN: ''
      TM_MASTERSERVER_PASSWORD: ''
      # The account_id under which your server will be available. (can be obtained from trackmania.io)
      TM_ACCOUNT_ID: ''
    depends_on:
      - tm1
    volumes:
      - UserData:/UserData

volumes:
    UserData: {}
```


# Contributing and project Governance 
Contributions are very welcome but features are best discussed in a issue beforehand to avoid dissapointment in case the design is not ideal.
The project also wont babysit contributions or tolerate obvious AI slop so please be concious about that before submitting a pull request. 
If you feel like the project should be in it's own organization, want to help maintain it or a crate in this project would be better off standalone please write me on discord or create a issue.
Im generally open for it but only if there is any demand :>   