<script lang="ts">
  import { Badge } from '$lib/components/ui/badge/index.js'
  import * as Card from '$lib/components/ui/card/index.js'
  import * as Table from '$lib/components/ui/table/index.js'
  import { toast } from 'svelte-sonner'
  import type { ImageList } from '../../gen/lapas_pb'
  import { api, message } from '$lib/api.svelte'

  let list = $state<ImageList | null>(null)
  api.listImages({}).then((l) => (list = l), (e) => toast.error(message(e)))
</script>

<Card.Root>
  <Card.Header>
    <Card.Title>Guest image</Card.Title>
    <Card.Description>
      Revisions of the guest OS; the newest one boots. Change it in admin mode or with <code>lapas image shell</code>.
    </Card.Description>
  </Card.Header>
  <Card.Content>
    {#if list?.pending}
      <p class="mb-3 text-sm">
        A pending revision exists{list.adminSession ? ' and an admin session works on it right now' : ''}.
      </p>
    {/if}
    <Table.Root>
      <Table.Header>
        <Table.Row>
          <Table.Head>Revision</Table.Head>
          <Table.Head>Parent</Table.Head>
          <Table.Head>Committed</Table.Head>
          <Table.Head>LAPAS</Table.Head>
          <Table.Head></Table.Head>
        </Table.Row>
      </Table.Header>
      <Table.Body>
        {#each list?.images.toReversed() ?? [] as image (image.revision)}
          <Table.Row>
            <Table.Cell class="font-medium">{image.revision}</Table.Cell>
            <Table.Cell>{image.parent ?? ''}</Table.Cell>
            <Table.Cell>{new Date(Number(image.committed) * 1000).toLocaleString()}</Table.Cell>
            <Table.Cell>{image.lapasVersion}</Table.Cell>
            <Table.Cell>{#if image.inUse}<Badge variant="secondary">in use</Badge>{/if}</Table.Cell>
          </Table.Row>
        {/each}
      </Table.Body>
    </Table.Root>
  </Card.Content>
</Card.Root>
