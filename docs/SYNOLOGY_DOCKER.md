# Déploiement Synology

Le conteneur lance le service web en mode headless, vérifie les favoris toutes
les 15 minutes et conserve sa configuration et ses téléchargements sur le NAS.
Le mode headless doit être disponible dans le binaire sous cette forme :

```text
rustyneko headless --bind 0.0.0.0:8765
```

## Installation avec Container Manager

1. Crée un dossier de projet, par exemple `/volume1/docker/rustyneko`.
2. Copie-y `Dockerfile`, `docker-compose.yml` et `.env.example` (renommé en
   `.env`). Place aussi le code Rust du dépôt dans ce dossier pour le build.
3. Vérifie les chemins `CONFIG_DIR` et `DOWNLOADS_DIR` dans `.env`. Les chemins
   relatifs sont résolus depuis le dossier du projet ; les chemins absolus sont
   pratiques pour les partages Synology, par exemple
   `/volume1/docker/rustyneko/config` et `/volume1/manga-downloads`.
4. Dans **Container Manager → Projet → Créer**, sélectionne le dossier du projet
   et démarre-le. Le premier démarrage compile le binaire et peut prendre du
   temps.
5. Ouvre `http://<adresse-du-NAS>:8765` depuis le réseau local si tu as choisi
   une adresse hôte accessible.
6. Dans **Bibliothèque → Résultats**, cherche une série puis clique sur
   **Ajouter aux favoris**. Les favoris sont stockés sous `/config` et servent
   au contrôle automatique des nouveaux chapitres.

L’application tourne avec l’UID/GID `10001:10001`. Pour des dossiers bind mount,
accorde l’accès en lecture/écriture à cet identifiant sur les dossiers `config`
et `downloads`, ou adapte `USER` dans le Dockerfile à l’UID/GID utilisés par ton
Synology. Les répertoires `/config` et `/downloads` sont les seuls emplacements
persistants nécessaires.

## Liaison réseau

Par défaut, Compose publie le port uniquement sur `127.0.0.1`. C’est adapté à un
accès via le reverse proxy DSM, qui peut transmettre vers `http://127.0.0.1:8765`.
Pour une exposition directe sur le LAN, règle `HOST_BIND_ADDRESS=0.0.0.0` dans
`.env` et crée une règle de pare-feu adaptée. N’expose pas le port sur Internet
sans authentification et TLS au niveau du reverse proxy.

Le service écoute dans le conteneur sur `0.0.0.0:8765`. Les réglages headless
sont fournis par variables d’environnement : `HAKUNEKO_POLL_SECONDS` (intervalle
entre les vérifications, par défaut 900 secondes), `HAKUNEKO_AUTO_DOWNLOAD`,
`HAKUNEKO_EXPORT_CBZ`, `HAKUNEKO_REQUEST_DELAY_MS`, `HAKUNEKO_DATA_DIR` et
`HAKUNEKO_DOWNLOAD_DIR`. Compose fixe les deux derniers à `/config` et
`/downloads`, qui sont persistés sur le NAS. Garde une cadence raisonnable pour
éviter d’envoyer trop de requêtes à WeebCentral.

## Synology ARM64 et buildx

Container Manager construit l’image pour l’architecture du NAS. Sur un poste
Linux avec Docker Buildx et l’émulation QEMU configurée, tu peux aussi créer explicitement l’image ARM64 puis
la transférer au NAS :

```sh
docker buildx build --platform linux/arm64 -t rustyneko:local --load .
```

Pour publier une image multi-architecture depuis un builder configuré :

```sh
docker buildx build --platform linux/amd64,linux/arm64 -t <registre>/rustyneko:latest --push .
```

Le NAS doit ensuite pouvoir tirer l’image du registre (ou importe l’image ARM64
locale avec `docker save`/`docker load`).

Le build utilise `--no-default-features`, donc n’inclut pas les dépendances
graphiques. Une compilation native sur le NAS ARM peut être lente au premier
démarrage ; le buildx ARM64 depuis une machine plus puissante évite cette attente.

Les journaux se consultent dans Container Manager ou avec `docker compose logs
-f rustyneko`. Pour arrêter ou mettre à jour le service : `docker compose down`,
puis `docker compose up -d --build` depuis le dossier du projet.
