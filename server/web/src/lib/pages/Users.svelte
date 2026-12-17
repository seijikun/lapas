<script lang="ts">
  import { Badge } from '$lib/components/ui/badge/index.js'
  import { Button } from '$lib/components/ui/button/index.js'
  import * as Card from '$lib/components/ui/card/index.js'
  import * as Dialog from '$lib/components/ui/dialog/index.js'
  import { Input } from '$lib/components/ui/input/index.js'
  import { Label } from '$lib/components/ui/label/index.js'
  import * as Table from '$lib/components/ui/table/index.js'
  import { toast } from 'svelte-sonner'
  import type { User } from '../../gen/lapas_pb'
  import { api, message } from '$lib/api.svelte'

  let users = $state<User[]>([])
  // the open dialog: adding a player, a new password for one, resetting one's home or deleting one
  type Kind = 'add' | 'password' | 'reset' | 'delete'
  let dialog = $state<{ kind: Kind; name: string } | null>(null)
  let form = $state({ name: '', displayName: '', password: '' })
  let busy = $state(false)

  async function load() {
    try {
      users = (await api.listUsers({})).users
    } catch (e) {
      toast.error(message(e))
    }
  }
  load()
  // online state changes when players boot or shut down guests
  $effect(() => {
    const timer = setInterval(load, 10_000)
    return () => clearInterval(timer)
  })

  function open(kind: Kind, name = '') {
    form = { name, displayName: '', password: '' }
    dialog = { kind, name }
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault()
    if (!dialog) return
    busy = true
    try {
      if (dialog.kind === 'add') {
        await api.addUser({ name: form.name, displayName: form.displayName || undefined, password: form.password })
        toast.success(`added ${form.name}`)
      } else if (dialog.kind === 'password') {
        await api.setPassword({ name: dialog.name, password: form.password })
        toast.success(`changed the password of ${dialog.name}`)
      } else if (dialog.kind === 'reset') {
        await api.resetHome({ name: dialog.name })
        toast.success(`reset the home folder of ${dialog.name}`)
      } else {
        await api.deleteUser({ name: dialog.name })
        toast.success(`deleted ${dialog.name}`)
      }
      dialog = null
      await load()
    } catch (e) {
      toast.error(message(e))
    } finally {
      busy = false
    }
  }
</script>

<Card.Root>
  <Card.Header>
    <Card.Title>Players</Card.Title>
    <Card.Description>Accounts the guests offer at their login.</Card.Description>
    <Card.Action><Button onclick={() => open('add')}>Add player</Button></Card.Action>
  </Card.Header>
  <Card.Content>
    <Table.Root>
      <Table.Header>
        <Table.Row>
          <Table.Head>Name</Table.Head>
          <Table.Head>Display name</Table.Head>
          <Table.Head>UID</Table.Head>
          <Table.Head>Status</Table.Head>
          <Table.Head class="text-right"></Table.Head>
        </Table.Row>
      </Table.Header>
      <Table.Body>
        {#each users as user (user.name)}
          <Table.Row>
            <Table.Cell class="font-medium">{user.name}</Table.Cell>
            <Table.Cell>{user.displayName ?? ''}</Table.Cell>
            <Table.Cell>{user.uid}</Table.Cell>
            <Table.Cell>
              {#if user.online}<Badge>online</Badge>{:else}<Badge variant="outline">offline</Badge>{/if}
            </Table.Cell>
            <Table.Cell class="space-x-2 text-right">
              <Button variant="outline" size="sm" onclick={() => open('password', user.name)}>Password</Button>
              <Button variant="outline" size="sm" disabled={user.online} onclick={() => open('reset', user.name)}>Reset home</Button>
              <Button variant="destructive" size="sm" disabled={user.online} onclick={() => open('delete', user.name)}>Delete</Button>
            </Table.Cell>
          </Table.Row>
        {:else}
          <Table.Row><Table.Cell colspan={5} class="text-center text-muted-foreground">No players yet.</Table.Cell></Table.Row>
        {/each}
      </Table.Body>
    </Table.Root>
  </Card.Content>
</Card.Root>

<Dialog.Root open={dialog !== null} onOpenChange={(o) => !o && (dialog = null)}>
  <Dialog.Content>
    <form class="grid gap-4" onsubmit={submit}>
      <Dialog.Header>
        <Dialog.Title>
          {#if dialog?.kind === 'add'}Add player{:else if dialog?.kind === 'password'}New password for {dialog.name}{:else if dialog?.kind === 'reset'}Reset the home folder of {dialog.name}?{:else}Delete {dialog?.name}?{/if}
        </Dialog.Title>
        {#if dialog?.kind === 'delete'}
          <Dialog.Description>This deletes the player's home folder with everything in it.</Dialog.Description>
        {:else if dialog?.kind === 'reset'}
          <Dialog.Description>This replaces the player's home folder with an empty one. Their account and password stay.</Dialog.Description>
        {/if}
      </Dialog.Header>
      {#if dialog?.kind === 'add'}
        <div class="grid gap-2">
          <Label for="name">Name</Label>
          <Input id="name" autocomplete="off" bind:value={form.name} />
        </div>
        <div class="grid gap-2">
          <Label for="display-name">Display name (optional)</Label>
          <Input id="display-name" autocomplete="off" bind:value={form.displayName} />
        </div>
      {/if}
      {#if dialog?.kind === 'add' || dialog?.kind === 'password'}
        <div class="grid gap-2">
          <Label for="new-password">Password</Label>
          <Input id="new-password" type="password" autocomplete="new-password" bind:value={form.password} />
        </div>
      {/if}
      <Dialog.Footer>
        <Button variant="outline" type="button" onclick={() => (dialog = null)}>Cancel</Button>
        {#if dialog?.kind === 'delete'}
          <Button variant="destructive" type="submit" disabled={busy}>Delete</Button>
        {:else if dialog?.kind === 'reset'}
          <Button variant="destructive" type="submit" disabled={busy}>Reset</Button>
        {:else}
          <Button type="submit" disabled={busy || !form.password || (dialog?.kind === 'add' && !form.name)}>Save</Button>
        {/if}
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>
