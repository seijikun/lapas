<script lang="ts">
  import * as Card from '$lib/components/ui/card/index.js'
  import { Label } from '$lib/components/ui/label/index.js'
  import { Switch } from '$lib/components/ui/switch/index.js'
  import { toast } from 'svelte-sonner'
  import { api, message } from '$lib/api.svelte'

  let enabled = $state(false)
  let busy = $state(true)

  api.getForwarding({}).then((f) => (enabled = f.enabled), (e) => toast.error(message(e))).finally(() => (busy = false))

  async function set(value: boolean) {
    busy = true
    try {
      enabled = (await api.setForwarding({ enabled: value })).enabled
    } catch (e) {
      toast.error(message(e))
    } finally {
      busy = false
    }
  }
</script>

<Card.Root>
  <Card.Header>
    <Card.Title>Internet</Card.Title>
    <Card.Description>Let the guests reach the internet (and resolve its names) through this server.</Card.Description>
  </Card.Header>
  <Card.Content>
    <div class="flex items-center gap-3">
      <!-- the switch shows what the server reports, also when switching failed -->
      <Switch id="forwarding" bind:checked={() => enabled, set} disabled={busy} />
      <Label for="forwarding">{enabled ? 'Guests are online' : 'Guests are offline'}</Label>
    </div>
  </Card.Content>
</Card.Root>
